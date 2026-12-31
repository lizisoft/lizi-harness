//! Bounded, source-only table context for precise document read receipts.
//! This projection changes only the compiled request, never the actual receipt.
use lizi_context::{CompiledContext, ContextCompiler};
use lizi_protocol::Role;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

const MAX_HITS: usize = 4;
const MAX_ROW_CHARS: usize = 580;
const MAX_EXTRA_CHARS: usize = 1180;
const FIELD_PREFIX: &str = ",\"row_originals\":";

type RowKey = (usize, usize);
type CellKey = (RowKey, usize);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct Coordinate {
    table: usize,
    row: usize,
    column: usize,
    paragraph: usize,
}

impl Coordinate {
    fn row_key(self) -> RowKey {
        (self.table, self.row)
    }

    fn cell_key(self) -> CellKey {
        (self.row_key(), self.column)
    }

    fn parse(id: &str) -> Option<Self> {
        let (table, tail) = id.strip_prefix('t')?.split_once('r')?;
        let (row, tail) = tail.split_once('c')?;
        let (column, paragraph) = tail.split_once('p')?;
        fn number(text: &str) -> Option<usize> {
            if text.is_empty()
                || text.starts_with('0')
                || !text.bytes().all(|byte| byte.is_ascii_digit())
            {
                return None;
            }
            text.parse().ok()
        }
        Some(Self {
            table: number(table)?,
            row: number(row)?,
            column: number(column)?,
            paragraph: number(paragraph)?,
        })
    }
}

struct Original {
    coordinate: Coordinate,
    id: String,
    text: String,
}

struct TableRow {
    originals: Vec<Original>,
    meaningful: Vec<usize>,
}

impl TableRow {
    fn new(mut originals: Vec<Original>) -> Option<Self> {
        originals.sort_by_key(|block| block.coordinate);
        if originals
            .windows(2)
            .any(|pair| pair[0].coordinate == pair[1].coordinate)
        {
            return None;
        }
        // A cell containing real text retains all its nonempty paragraphs.
        // A fully empty cell has one actual representative, regardless of how
        // many layout-only empty paragraphs the document contains in that cell.
        let mut meaningful = Vec::new();
        let mut start = 0;
        while start < originals.len() {
            let column = originals[start].coordinate.column;
            let end = start
                + originals[start..]
                    .iter()
                    .take_while(|block| block.coordinate.column == column)
                    .count();
            let before = meaningful.len();
            meaningful
                .extend((start..end).filter(|index| !originals[*index].text.trim().is_empty()));
            if meaningful.len() == before {
                meaningful.push(start);
            }
            start = end;
        }
        Some(Self {
            originals,
            meaningful,
        })
    }

    fn get(&self, coordinate: Coordinate) -> Option<&Original> {
        let index = self
            .originals
            .binary_search_by_key(&coordinate, |block| block.coordinate)
            .ok()?;
        self.originals.get(index)
    }
}

/// Index only the actual original source coordinates, never an inferred ID or
/// a value from model text. The source is immutable for this revision turn.
pub(super) struct TableContext {
    rows: BTreeMap<RowKey, TableRow>,
}

impl TableContext {
    pub(super) fn new(evidence: &Value) -> Self {
        let mut rows: BTreeMap<RowKey, Vec<Original>> = BTreeMap::new();
        let mut invalid_rows = HashSet::new();
        for block in evidence["source"].as_array().into_iter().flatten() {
            let Some(id) = block["id"].as_str() else {
                continue;
            };
            let Some(coordinate) = Coordinate::parse(id) else {
                continue;
            };
            let Some(text) = block["text"].as_str() else {
                invalid_rows.insert(coordinate.row_key());
                continue;
            };
            rows.entry(coordinate.row_key())
                .or_default()
                .push(Original {
                    coordinate,
                    id: id.to_owned(),
                    text: text.to_owned(),
                });
        }
        Self {
            rows: rows
                .into_iter()
                .filter_map(|(key, originals)| {
                    if invalid_rows.contains(&key) {
                        None
                    } else {
                        TableRow::new(originals).map(|row| (key, row))
                    }
                })
                .collect(),
        }
    }

    fn original(&self, coordinate: Coordinate) -> Option<&Original> {
        self.rows.get(&coordinate.row_key())?.get(coordinate)
    }

    /// Add original neighbor data only to genuine, successful, small read
    /// groups. Walk forward so later reads do not rewrite an already-sent
    /// prefix. Larger reads still count toward coverage of already-read rows.
    pub(super) fn enrich(&self, compiled: &mut CompiledContext, budget: usize) {
        if self.rows.is_empty() || compiled.estimated_tokens >= budget {
            return;
        }
        let mut calls: HashMap<String, (usize, bool)> = HashMap::new();
        let mut receipts: HashMap<String, usize> = HashMap::new();
        for message in &compiled.messages {
            if message.role == Role::Assistant {
                for call in &message.tool_calls {
                    let entry = calls.entry(call.id.clone()).or_insert((0, false));
                    entry.0 += 1;
                    entry.1 = call.name == "doc_read";
                }
            } else if message.role == Role::Tool {
                if let Some(id) = &message.tool_call_id {
                    *receipts.entry(id.clone()).or_default() += 1;
                }
            }
        }

        let mut seen = HashSet::new();
        let mut seen_empty_cells = HashSet::new();
        let mut enriched = HashSet::new();
        let mut used_chars = 0usize;
        let mut current_group = HashSet::new();
        for message in &mut compiled.messages {
            if message.role == Role::Assistant {
                current_group.clear();
                current_group.extend(message.tool_calls.iter().map(|call| call.id.clone()));
                continue;
            }
            if message.role != Role::Tool {
                current_group.clear();
                continue;
            }
            let Some(call_id) = message.tool_call_id.as_ref() else {
                continue;
            };
            if !current_group.remove(call_id)
                || message.tool_name.as_deref() != Some("doc_read")
                || calls.get(call_id) != Some(&(1, true))
                || receipts.get(call_id) != Some(&1)
            {
                continue;
            }
            let Ok(receipt) = serde_json::from_str::<Value>(&message.content) else {
                continue;
            };
            if receipt["ok"] != true {
                continue;
            }
            let Some(blocks) = receipt["blocks"].as_array() else {
                continue;
            };
            let mut hits: BTreeMap<RowKey, Vec<usize>> = BTreeMap::new();
            for block in blocks {
                let Some((coordinate, complete)) = self.read_hit(block) else {
                    continue;
                };
                hits.entry(coordinate.row_key())
                    .or_default()
                    .push(coordinate.column);
                if complete {
                    seen.insert(coordinate);
                    if self
                        .original(coordinate)
                        .is_some_and(|original| original.text.trim().is_empty())
                    {
                        seen_empty_cells.insert(coordinate.cell_key());
                    }
                }
            }
            if let Some(existing) = receipt.get("row_originals") {
                // Idempotent if a caller projects the same compiled context
                // again. Do not overwrite any pre-existing result fields.
                used_chars = used_chars
                    .saturating_add(FIELD_PREFIX.len() + existing.to_string().chars().count());
                if let Some(rows) = existing.as_array() {
                    for item in rows {
                        let Some((coordinate, complete)) = self.read_hit(item) else {
                            continue;
                        };
                        if complete {
                            enriched.insert(coordinate.row_key());
                        }
                    }
                }
                continue;
            }
            if blocks.is_empty() || blocks.len() > MAX_HITS {
                continue;
            }

            let room = budget.saturating_sub(compiled.estimated_tokens);
            let extra_limit = MAX_EXTRA_CHARS
                .saturating_sub(used_chars)
                .min(room.saturating_mul(3));
            if extra_limit <= FIELD_PREFIX.len() + 2 {
                continue;
            }
            let mut additions = Vec::new();
            let mut added_rows = Vec::new();
            let mut extra_chars = FIELD_PREFIX.len() + 2;
            for (key, columns) in hits {
                if enriched.contains(&key) {
                    continue;
                }
                let Some(row) = self.rows.get(&key) else {
                    continue;
                };
                let mut candidates: Vec<_> = row
                    .meaningful
                    .iter()
                    .map(|index| &row.originals[*index])
                    .filter(|block| {
                        !columns.contains(&block.coordinate.column)
                            && !seen.contains(&block.coordinate)
                            && !(block.text.trim().is_empty()
                                && seen_empty_cells.contains(&block.coordinate.cell_key()))
                    })
                    .collect();
                // Prefer adjacent actual columns, without assuming that every
                // numeric column or paragraph exists in this sparse table.
                candidates.sort_by_key(|block| {
                    let distance = columns
                        .iter()
                        .map(|column| column.abs_diff(block.coordinate.column))
                        .min()
                        .unwrap_or(usize::MAX);
                    (distance, block.coordinate)
                });
                let mut selected = Vec::new();
                let mut row_chars = 2;
                for block in candidates {
                    if block.text.chars().take(MAX_ROW_CHARS + 1).count() > MAX_ROW_CHARS {
                        continue;
                    }
                    let pair = json!([block.id.as_str(), block.text.as_str()]);
                    let pair_chars = pair.to_string().chars().count();
                    let row_extra = pair_chars + usize::from(!selected.is_empty());
                    let total_extra =
                        pair_chars + usize::from(!additions.is_empty() || !selected.is_empty());
                    if row_chars + row_extra > MAX_ROW_CHARS
                        || extra_chars + total_extra > extra_limit
                    {
                        continue;
                    }
                    row_chars += row_extra;
                    extra_chars += total_extra;
                    selected.push((block.coordinate, pair));
                }
                if selected.is_empty() {
                    continue;
                }
                selected.sort_by_key(|(coordinate, _)| *coordinate);
                additions.extend(selected.into_iter().map(|(_, pair)| pair));
                added_rows.push(key);
            }
            if additions.is_empty() {
                continue;
            }
            let extra = format!("{FIELD_PREFIX}{}", Value::Array(additions));
            let actual_extra = extra.chars().count();
            if actual_extra > extra_limit {
                continue;
            }
            // Insert just before the closing object brace. Preserve every
            // existing byte, including key order, whitespace and failure data.
            let end = message.content.trim_end().len();
            if !message.content[..end].ends_with('}') {
                continue;
            }
            let insertion = end - 1;
            let old_tokens = ContextCompiler::estimate_tokens(&message.content);
            let mut replacement = message.content.clone();
            replacement.insert_str(insertion, &extra);
            let delta = ContextCompiler::estimate_tokens(&replacement).saturating_sub(old_tokens);
            if compiled.estimated_tokens.saturating_add(delta) > budget {
                continue;
            }
            message.content = replacement;
            compiled.estimated_tokens += delta;
            used_chars += actual_extra;
            enriched.extend(added_rows);
        }
    }

    /// Accept both the compact model-facing array and the complete legacy
    /// object. A referenced or truncated receipt cannot stand in for a literal
    /// source already read; partial hits must match their true byte slice.
    fn read_hit(&self, row: &Value) -> Option<(Coordinate, bool)> {
        let (id, text, meta) = if let Some(items) = row.as_array() {
            (
                items.first()?.as_str()?,
                items.get(1)?.as_str()?,
                items.get(2),
            )
        } else {
            (row["id"].as_str()?, row["text"].as_str()?, Some(row))
        };
        let coordinate = Coordinate::parse(id)?;
        let original = self.original(coordinate)?;
        if original.id != id {
            return None;
        }
        let offset = match meta.and_then(|fields| fields.get("text_offset")) {
            Some(value) => usize::try_from(value.as_u64()?).ok()?,
            None => 0,
        };
        if meta
            .and_then(|fields| fields.get("text_bytes"))
            .is_some_and(|bytes| bytes.as_u64() != Some(original.text.len() as u64))
        {
            return None;
        }
        let end = offset.checked_add(text.len())?;
        if original.text.get(offset..end)? != text {
            return None;
        }
        let complete = offset == 0
            && text == original.text.as_str()
            && !meta.is_some_and(|fields| fields["text_truncated"] == true);
        Some((coordinate, complete))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::{Message, ToolCall};

    fn source(entries: &[(&str, &str)]) -> Value {
        json!({"source":entries.iter().map(|(id,text)|json!({"id":id,"text":text})).collect::<Vec<_>>()})
    }

    fn compiled() -> CompiledContext {
        CompiledContext {
            immutable_prefix: "fixed system".into(),
            prefix_hash: "hash".into(),
            messages: Vec::new(),
            estimated_tokens: 20,
        }
    }

    fn read(compiled: &mut CompiledContext, call: &str, receipt: Value) {
        let content = receipt.to_string();
        compiled.estimated_tokens += ContextCompiler::estimate_tokens(&content) + 10;
        compiled.messages.push(Message::assistant(
            "",
            vec![ToolCall {
                id: call.into(),
                name: "doc_read".into(),
                arguments: json!({}),
            }],
        ));
        compiled
            .messages
            .push(Message::tool(call, "doc_read", content));
    }

    fn receipt(compiled: &CompiledContext, index: usize) -> Value {
        serde_json::from_str(&compiled.messages[index].content).unwrap()
    }

    #[test]
    fn sparse_cells_keep_real_columns_and_every_separate_empty_cell() {
        let mut entries = vec![
            ("t1r1c1p84", "Anchor"),
            ("t1r1c2p3", "Sibling"),
            ("t1r1c3p7", ""),
            ("t1r1c4p2", "  "),
        ];
        let empty_ids: Vec<_> = (1..84).map(|n| format!("t1r1c1p{n}")).collect();
        entries.extend(empty_ids.iter().map(|id| (id.as_str(), "")));
        entries.extend([("t1r1c2p1", ""), ("t1r1c2p2", ""), ("t1r1c3p8", "")]);
        let table = TableContext::new(&source(&entries));
        let mut ctx = compiled();
        let actual = json!({"ok":true,"version":2,"blocks":[["t1r1c1p84","Anchor",{"current":"Edited"}]],"checks":{"ok":false,"code":"KEEP"}});
        read(&mut ctx, "a", actual.clone());
        table.enrich(&mut ctx, 4096);
        let mut enriched = receipt(&ctx, 1);
        assert_eq!(
            enriched["row_originals"],
            json!([
                ["t1r1c2p3", "Sibling"],
                ["t1r1c3p7", ""],
                ["t1r1c4p2", "  "]
            ])
        );
        enriched.as_object_mut().unwrap().remove("row_originals");
        assert_eq!(enriched, actual);
    }

    #[test]
    fn every_small_group_is_processed_in_order_without_repeating_rows() {
        let table = TableContext::new(&source(&[
            ("t1r1c1p1", "A"),
            ("t1r1c2p1", "B"),
            ("t1r2c1p1", "C"),
            ("t1r2c3p5", "D"),
            ("t2r1c1p1", "E"),
            ("t2r1c2p2", "F"),
        ]));
        let mut ctx = compiled();
        read(
            &mut ctx,
            "one",
            json!({"ok":true,"version":0,"blocks":[["t1r1c1p1","A"]]}),
        );
        read(
            &mut ctx,
            "two",
            json!({"ok":true,"version":0,"blocks":[["t1r1c2p1","B"],["t1r2c1p1","C"]]}),
        );
        read(
            &mut ctx,
            "three",
            json!({"ok":true,"version":0,"blocks":[["t2r1c1p1","E"]]}),
        );
        table.enrich(&mut ctx, 4096);
        assert_eq!(
            receipt(&ctx, 1)["row_originals"],
            json!([["t1r1c2p1", "B"]])
        );
        assert_eq!(
            receipt(&ctx, 3)["row_originals"],
            json!([["t1r2c3p5", "D"]])
        );
        assert_eq!(
            receipt(&ctx, 5)["row_originals"],
            json!([["t2r1c2p2", "F"]])
        );
        let before: Vec<_> = ctx.messages.iter().map(|m| m.content.clone()).collect();
        table.enrich(&mut ctx, 4096);
        assert_eq!(
            ctx.messages
                .iter()
                .map(|m| m.content.clone())
                .collect::<Vec<_>>(),
            before
        );
    }

    #[test]
    fn fully_retrieved_rows_and_large_pages_need_no_neighbor_addition() {
        let table = TableContext::new(&source(&[
            ("t1r1c1p1", "A"),
            ("t1r1c2p1", "B"),
            ("t1r2c1p1", "C"),
            ("t1r2c2p1", "D"),
            ("t1r3c1p1", "E"),
            ("t1r3c2p1", "F"),
        ]));
        let mut ctx = compiled();
        read(
            &mut ctx,
            "page",
            json!({"ok":true,"version":0,"blocks":[["t1r1c1p1","A"],["t1r1c2p1","B"],["t1r2c1p1","C"],["t1r2c2p1","D"],["t1r3c1p1","E"]]}),
        );
        read(
            &mut ctx,
            "same",
            json!({"ok":true,"version":0,"blocks":[["t1r1c1p1","A"]]}),
        );
        read(
            &mut ctx,
            "new",
            json!({"ok":true,"version":0,"blocks":[["t1r3c1p1","E"]]}),
        );
        table.enrich(&mut ctx, 4096);
        assert!(receipt(&ctx, 1).get("row_originals").is_none());
        assert!(receipt(&ctx, 3).get("row_originals").is_none());
        assert_eq!(
            receipt(&ctx, 5)["row_originals"],
            json!([["t1r3c2p1", "F"]])
        );
    }

    #[test]
    fn only_genuine_successful_matching_reads_can_be_enriched() {
        let table = TableContext::new(&source(&[
            ("t1r1c1p1", "A"),
            ("t1r1c2p1", "B"),
            ("t1r2c1p1", "X"),
            ("t1r2c1p1", "Y"),
            ("t1r2c2p1", "Z"),
        ]));
        let mut ctx = compiled();
        read(
            &mut ctx,
            "failed",
            json!({"ok":false,"blocks":[["t1r1c1p1","A"]]}),
        );
        read(
            &mut ctx,
            "wrong",
            json!({"ok":true,"blocks":[["t1r1c1p1","wrong"]]}),
        );
        read(
            &mut ctx,
            "short",
            json!({"ok":true,"blocks":[["t","A"],["t1r","B"],["t1r1c1p","C"]]}),
        );
        read(
            &mut ctx,
            "ambiguous",
            json!({"ok":true,"blocks":[["t1r2c1p1","X"]]}),
        );
        ctx.messages.push(Message::user(
            json!({"ok":true,"blocks":[["t1r1c1p1","A"]]}).to_string(),
        ));
        ctx.messages.push(Message::tool(
            "unpaired",
            "doc_read",
            json!({"ok":true,"blocks":[["t1r1c1p1","A"]]}).to_string(),
        ));
        let before: Vec<_> = ctx.messages.iter().map(|m| m.content.clone()).collect();
        table.enrich(&mut ctx, 4096);
        assert_eq!(
            ctx.messages
                .iter()
                .map(|m| m.content.clone())
                .collect::<Vec<_>>(),
            before
        );
    }

    #[test]
    fn same_row_context_uses_exact_source_and_fits_character_and_token_budgets() {
        let text = "邻格\n\"原文\"".repeat(40);
        let oversized = "overlimit".repeat(100);
        let table = TableContext::new(&source(&[
            ("t1r1c1p1", "A"),
            ("t1r1c2p1", text.as_str()),
            ("t1r1c3p1", oversized.as_str()),
            ("t1r1c4p1", "C"),
            ("t1r2c1p1", "D"),
            ("t1r2c2p1", text.as_str()),
            ("t1r2c3p1", "E"),
            ("t1r3c1p1", "F"),
            ("t1r3c2p1", text.as_str()),
            ("t1r3c3p1", "G"),
        ]));
        let mut ctx = compiled();
        read(
            &mut ctx,
            "one",
            json!({"ok":true,"version":0,"blocks":[["t1r1c1p1","A"]]}),
        );
        read(
            &mut ctx,
            "two",
            json!({"ok":true,"version":0,"blocks":[["t1r2c1p1","D"]]}),
        );
        read(
            &mut ctx,
            "three",
            json!({"ok":true,"version":0,"blocks":[["t1r3c1p1","F"]]}),
        );
        let mut limited = ctx.clone();
        let old = limited.estimated_tokens;
        table.enrich(&mut limited, old + 16);
        assert!(limited.estimated_tokens <= old + 16);
        let old_chars: usize = ctx.messages.iter().map(|m| m.content.chars().count()).sum();
        table.enrich(&mut ctx, 4096);
        let added: usize = ctx
            .messages
            .iter()
            .map(|m| m.content.chars().count())
            .sum::<usize>()
            - old_chars;
        assert!(added <= MAX_EXTRA_CHARS);
        for index in [1, 3, 5] {
            if let Some(rows) = receipt(&ctx, index).get("row_originals") {
                assert!(rows.to_string().chars().count() <= MAX_ROW_CHARS);
                for row in rows.as_array().unwrap() {
                    let coord = Coordinate::parse(row[0].as_str().unwrap()).unwrap();
                    assert_eq!(
                        row[1].as_str(),
                        Some(table.original(coord).unwrap().text.as_str())
                    );
                }
            }
        }
        assert!(receipt(&ctx, 1)["row_originals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row[0] == "t1r1c4p1"));
    }

    #[test]
    fn existing_prefix_is_preserved_and_partial_legacy_reads_are_validated() {
        let table = TableContext::new(&source(&[
            ("t1r1c1p1", "原件片段"),
            ("t1r1c3p4", "neighbor"),
            ("t1r2c1p1", "x"),
            ("t1r2c2p1", "y"),
        ]));
        let mut earlier = compiled();
        read(
            &mut earlier,
            "old",
            json!({"ok":true,"version":0,"blocks":[{"id":"t1r1c1p1","text":"片段","text_truncated":true,"text_offset":6,"text_bytes":12}]}),
        );
        let raw = earlier.messages[1].content.clone();
        let mut later = earlier.clone();
        read(
            &mut later,
            "next",
            json!({"ok":true,"version":0,"blocks":[["t1r2c1p1","x"]]}),
        );
        table.enrich(&mut earlier, 4096);
        table.enrich(&mut later, 4096);
        assert_eq!(earlier.messages[1].content, later.messages[1].content);
        assert!(earlier.messages[1]
            .content
            .starts_with(&raw[..raw.len() - 1]));
        assert_eq!(
            receipt(&earlier, 1)["row_originals"],
            json!([["t1r1c3p4", "neighbor"]])
        );
        assert_eq!(earlier.immutable_prefix, "fixed system");
        assert_eq!(earlier.prefix_hash, "hash");
    }
}
