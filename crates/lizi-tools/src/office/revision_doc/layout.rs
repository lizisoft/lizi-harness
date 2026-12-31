use super::{w, W};
use anyhow::{ensure, Context, Result};
use roxmltree::{Document, Node};
use std::collections::BTreeMap;

/// A source position in the logical grid, independent of its text or run
/// layout. Continuation cells have their own physical row and are read-only.
#[derive(Clone, Copy)]
pub(super) struct CellParagraph {
    pub table: usize,
    pub row: usize,
    pub column: usize,
    pub span: usize,
    pub paragraph: usize,
    pub editable: bool,
}

impl CellParagraph {
    pub fn id(&self) -> String {
        format!(
            "t{}r{}c{}p{}",
            self.table, self.row, self.column, self.paragraph
        )
    }
}

pub(super) type Locations = BTreeMap<usize, CellParagraph>;

pub(super) fn main_body(node: Node<'_, '_>) -> bool {
    w(node, "body")
        && node.parent().is_some_and(|document| {
            w(document, "document") && document.parent().is_some_and(|root| root.is_root())
        })
}

pub(super) fn editable(paragraph: Node<'_, '_>, locations: &Locations) -> bool {
    paragraph.parent().is_some_and(main_body)
        || locations
            .get(&paragraph.range().start)
            .is_some_and(|location| location.editable)
}

/// Count all outermost tables, even when one is unsupported or wrapped by a
/// content control. Nested tables cannot shift the numbering of later tables.
pub(super) fn locations(doc: &Document<'_>) -> Locations {
    let mut result = Locations::new();
    let mut outer_end = 0;
    let mut index = 0;
    let mut numbering_reliable = true;
    for table in doc.descendants().filter(|node| w(*node, "tbl")) {
        if table.range().start < outer_end {
            continue;
        }
        outer_end = table.range().end;
        // A table in a text box belongs to that drawing rather than the
        // main document flow. A revision or alternate-content choice can
        // change which top-level tables are visible, so later table
        // numbers cannot safely be inferred.
        let mut in_body = false;
        let mut ancillary = false;
        let mut conditional = false;
        for ancestor in table.ancestors().skip(1) {
            if main_body(ancestor) {
                in_body = true;
                break;
            }
            ancillary |= w(ancestor, "p") || w(ancestor, "txbxContent");
            conditional |= ancestor.is_element()
                && (ancestor.tag_name().name() == "AlternateContent"
                    || ["ins", "del", "moveFrom", "moveTo"]
                        .iter()
                        .any(|name| w(ancestor, name)));
        }
        if !in_body || ancillary {
            continue;
        }
        numbering_reliable &= !conditional;
        index += 1;
        if numbering_reliable && table.parent().is_some_and(main_body) {
            // Do not publish guessed coordinates from a partially parsed grid.
            // Other tables and ordinary paragraphs remain independently editable.
            if let Ok(entries) = table_locations(table, index) {
                result.extend(entries);
            }
        }
    }
    result
}

fn elements<'a, 'input>(node: Node<'a, 'input>) -> impl Iterator<Item = Node<'a, 'input>> {
    node.children().filter(|child| child.is_element())
}

fn ordinary_container(node: Node<'_, '_>) -> Result<()> {
    ensure!(
        node.children().all(|child| {
            !child.is_text() || child.text().is_some_and(|text| text.trim().is_empty())
        }),
        "invalid table container"
    );
    Ok(())
}

fn ordinary_properties(node: Node<'_, '_>) -> Result<()> {
    ordinary_container(node)?;
    ensure!(
        !node
            .descendants()
            .skip(1)
            .filter(|child| child.is_element())
            .any(|child| {
                let tag = child.tag_name();
                let name = tag.name();
                if name == "AlternateContent" {
                    return true;
                }
                if tag.namespace() != Some(W) {
                    return false;
                }
                let revised = name.ends_with("Change")
                    || matches!(
                        name,
                        "ins" | "del" | "moveFrom" | "moveTo" | "cellIns" | "cellDel" | "cellMerge"
                    );
                let complex = matches!(name, "hMerge" | "p" | "tbl" | "tr" | "tc");
                let nested_grid =
                    matches!(name, "gridSpan" | "gridBefore" | "gridAfter" | "vMerge")
                        && child.parent() != Some(node);
                revised || complex || nested_grid
            }),
        "complex table properties"
    );
    Ok(())
}

fn property<'a, 'input>(
    properties: Option<Node<'a, 'input>>,
    name: &str,
) -> Result<Option<Node<'a, 'input>>> {
    let Some(properties) = properties else {
        return Ok(None);
    };
    let mut matches = elements(properties).filter(|node| w(*node, name));
    let value = matches.next();
    ensure!(matches.next().is_none(), "duplicate table property");
    if let Some(node) = value {
        ordinary_container(node)?;
        ensure!(
            elements(node).next().is_none()
                && node.attributes().all(|attribute| {
                    attribute.namespace() == Some(W) && attribute.name() == "val"
                }),
            "invalid grid property"
        );
    }
    Ok(value)
}

fn grid_number(properties: Option<Node<'_, '_>>, name: &str, default: usize) -> Result<usize> {
    property(properties, name)?.map_or(Ok(default), |node| {
        node.attribute((W, "val"))
            .context("missing grid value")?
            .trim()
            .parse()
            .context("invalid grid value")
    })
}

#[derive(PartialEq, Eq)]
enum VerticalMerge {
    None,
    Restart,
    Continue,
}

fn vertical_merge(properties: Option<Node<'_, '_>>) -> Result<VerticalMerge> {
    let Some(node) = property(properties, "vMerge")? else {
        return Ok(VerticalMerge::None);
    };
    match node.attribute((W, "val")) {
        Some("restart") => Ok(VerticalMerge::Restart),
        None | Some("continue") => Ok(VerticalMerge::Continue),
        _ => anyhow::bail!("invalid vertical merge"),
    }
}

fn table_locations(table: Node<'_, '_>, index: usize) -> Result<Locations> {
    ordinary_container(table)?;
    let mut width = None;
    let mut properties = None;
    let mut row = 0;
    let mut active_merges = BTreeMap::new();
    let mut result = Locations::new();
    for child in elements(table) {
        if w(child, "tblPr") && properties.is_none() && width.is_none() {
            ordinary_properties(child)?;
            properties = Some(child);
        } else if w(child, "tblGrid") && width.is_none() {
            ordinary_container(child)?;
            ensure!(
                elements(child).all(|col| w(col, "gridCol") && elements(col).next().is_none()),
                "complex table grid"
            );
            let columns = elements(child).count();
            ensure!(columns > 0, "empty table grid");
            width = Some(columns);
        } else if w(child, "tr") {
            let columns = width.context("missing table grid")?;
            row += 1;
            active_merges = row_locations(child, index, row, columns, &active_merges, &mut result)?;
        } else {
            anyhow::bail!("complex table structure");
        }
    }
    ensure!(row > 0, "empty table");
    Ok(result)
}

fn row_locations(
    row: Node<'_, '_>,
    table: usize,
    row_number: usize,
    width: usize,
    active_merges: &BTreeMap<usize, usize>,
    result: &mut Locations,
) -> Result<BTreeMap<usize, usize>> {
    ordinary_container(row)?;
    let mut properties = None;
    let mut cells = elements(row).peekable();
    if cells.peek().is_some_and(|node| w(*node, "tblPrEx")) {
        ordinary_properties(cells.next().unwrap())?;
    }
    if cells.peek().is_some_and(|node| w(*node, "trPr")) {
        let node = cells.next().unwrap();
        ordinary_properties(node)?;
        properties = Some(node);
    }
    // A duplicate or misplaced properties element is rejected below.
    let mut column = grid_number(properties, "gridBefore", 0)?;
    let after = grid_number(properties, "gridAfter", 0)?;
    let mut next_merges = BTreeMap::new();
    let mut count = 0;
    for cell in cells {
        ensure!(w(cell, "tc"), "complex table row");
        ordinary_container(cell)?;
        count += 1;
        let mut children = elements(cell).peekable();
        let properties = if children.peek().is_some_and(|node| w(*node, "tcPr")) {
            let node = children.next().unwrap();
            ordinary_properties(node)?;
            Some(node)
        } else {
            None
        };
        let span = grid_number(properties, "gridSpan", 1)?;
        let end = column.checked_add(span).context("table grid overflow")?;
        ensure!(span > 0 && end <= width, "cell exceeds logical grid");
        let merge = vertical_merge(properties)?;
        if merge == VerticalMerge::Continue {
            ensure!(
                active_merges.get(&column) == Some(&span),
                "vertical merge has no matching cell in preceding row"
            );
        }
        if merge != VerticalMerge::None {
            next_merges.insert(column, span);
        }
        // The cell's direct paragraphs have reliable coordinates even if
        // it also contains a nested table or a wrapper. Keep such a cell
        // read-only, and leave the nested paragraphs without table coordinates.
        let children: Vec<_> = children.collect();
        ensure!(
            !children.is_empty() && !children.iter().any(|node| w(*node, "tcPr")),
            "invalid table cell"
        );
        let editable =
            merge != VerticalMerge::Continue && children.iter().all(|child| w(*child, "p"));
        for (i, paragraph) in children.iter().filter(|node| w(**node, "p")).enumerate() {
            result.insert(
                paragraph.range().start,
                CellParagraph {
                    table,
                    row: row_number,
                    column: column + 1,
                    span,
                    paragraph: i + 1,
                    editable,
                },
            );
        }
        column = end;
    }
    ensure!(
        count > 0 && column.checked_add(after) == Some(width),
        "row does not match logical grid"
    );
    Ok(next_merges)
}
