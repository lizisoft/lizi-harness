use super::{replace_ranges, rewrite_text_node, w, Edit};
use anyhow::{ensure, Context, Result};
use roxmltree::Node;
use std::{collections::BTreeMap, ops::Range};

/// Bound the sum of the (trimmed) LCS matrices for a render. No model or
/// deadline-dependent heuristics are involved in apply or verification.
pub(super) const DIFF_BUDGET: usize = 4_000_000;

const AMBIGUOUS_STYLE: &str =
    "无法唯一确定新文字应保留的原有格式，请将修改范围缩小到具体的原文片段。";

struct Run<'a, 'input: 'a> {
    node: Node<'a, 'input>,
    start: usize,
    end: usize,
    style: usize,
}

type Patches = BTreeMap<usize, Vec<(Range<usize>, String)>>;

fn run_at(runs: &[Run<'_, '_>], position: usize) -> usize {
    runs.partition_point(|run| run.end <= position)
}

fn insertion_run(runs: &[Run<'_, '_>], position: usize, target: &Range<usize>) -> Result<usize> {
    // The original target (not its trimmed diff) establishes which side
    // owns an insertion at an edge. Within a run there is no ambiguity.
    if position == target.start {
        return Ok(run_at(runs, position));
    }
    if position == target.end {
        return Ok(run_at(runs, position - 1));
    }
    let left = run_at(runs, position - 1);
    let right = run_at(runs, position);
    ensure!(runs[left].style == runs[right].style, "{AMBIGUOUS_STYLE}");
    Ok(left)
}

fn anchor(runs: &[Run<'_, '_>], range: &Range<usize>, target: &Range<usize>) -> Result<usize> {
    if range.is_empty() {
        insertion_run(runs, range.start, target)
    } else {
        Ok(run_at(runs, range.start))
    }
}

fn distribute(
    runs: &[Run<'_, '_>],
    patch: &Edit<'_>,
    target: &Range<usize>,
    changes: &mut Patches,
) -> Result<()> {
    let first = anchor(runs, &patch.range, target)?;
    if patch.range.is_empty() {
        let offset = patch.range.start - runs[first].start;
        changes
            .entry(first)
            .or_default()
            .push((offset..offset, patch.replacement.to_string()));
    } else {
        let last = run_at(runs, patch.range.end - 1);
        for (index, run) in runs.iter().enumerate().take(last + 1).skip(first) {
            let left = patch.range.start.saturating_sub(run.start);
            let right = patch.range.end.min(run.end) - run.start;
            let replacement = if index == first {
                patch.replacement
            } else {
                ""
            };
            changes
                .entry(index)
                .or_default()
                .push((left..right, replacement.to_string()));
        }
    }
    Ok(())
}

fn chars_with_offsets(text: &str) -> (Vec<char>, Vec<usize>) {
    let (mut offsets, chars): (Vec<_>, Vec<_>) = text.char_indices().unzip();
    offsets.push(text.len());
    (chars, offsets)
}

fn same_prefix(old: &[char], new: &[char]) -> usize {
    old.iter().zip(new).take_while(|(a, b)| a == b).count()
}

fn same_suffix(old: &[char], new: &[char]) -> usize {
    old.iter()
        .rev()
        .zip(new.iter().rev())
        .take_while(|(a, b)| a == b)
        .count()
}

struct Lcs {
    scores: Vec<u16>,
    width: usize,
}

impl Lcs {
    fn new(old: &[char], new: &[char], budget: &mut usize) -> Result<Self> {
        let width = new.len() + 1;
        let cells = (old.len() + 1)
            .checked_mul(width)
            .context("差异核对范围过大。")?;
        ensure!(
            cells <= *budget,
            "实际文字差异过大，无法可靠保留原格式，请将修改拆成更小的原文片段。"
        );
        *budget -= cells;
        let mut result = Self {
            scores: vec![0; cells],
            width,
        };
        for i in (0..old.len()).rev() {
            for j in (0..new.len()).rev() {
                let value = if old[i] == new[j] {
                    1 + result.get(i + 1, j + 1)
                } else {
                    result.get(i + 1, j).max(result.get(i, j + 1))
                };
                result.scores[i * width + j] = value;
            }
        }
        Ok(result)
    }

    fn get(&self, i: usize, j: usize) -> u16 {
        self.scores[i * self.width + j]
    }

    fn matches(&self, old: &[char], new: &[char], offset: usize) -> Vec<(usize, usize)> {
        let mut result = Vec::new();
        let (mut i, mut j) = (0, 0);
        while i < old.len() && j < new.len() {
            if old[i] == new[j] {
                result.push((offset + i, offset + j));
                i += 1;
                j += 1;
            } else if self.get(i + 1, j) >= self.get(i, j + 1) {
                i += 1;
            } else {
                j += 1;
            }
        }
        result
    }

    /// An equal pair can participate in an optimal alignment precisely when
    /// the longest prefix, that pair, and the longest suffix add up to the
    /// global score. Do not guess between different original run styles.
    fn check_styles(
        &self,
        old: &[char],
        new: &[char],
        old_styles: &[usize],
        new_styles: &[usize],
    ) -> Result<()> {
        let optimum = self.get(0, 0);
        let mut previous = vec![0u16; self.width];
        let mut current = vec![0u16; self.width];
        for (i, &a) in old.iter().enumerate() {
            for (j, &b) in new.iter().enumerate() {
                current[j + 1] = if a == b {
                    let score = previous[j] + 1;
                    if score + self.get(i + 1, j + 1) == optimum {
                        ensure!(old_styles[i] == new_styles[j], "{AMBIGUOUS_STYLE}");
                    }
                    score
                } else {
                    previous[j + 1].max(current[j])
                };
            }
            std::mem::swap(&mut previous, &mut current);
        }
        Ok(())
    }
}

fn changed_slices<'a>(
    source: &str,
    edit: &Edit<'a>,
    runs: &[Run<'_, '_>],
    budget: &mut usize,
) -> Result<Vec<Edit<'a>>> {
    let original = &source[edit.range.clone()];
    if original == edit.replacement {
        return Ok(Vec::new());
    }
    let (old, old_offsets) = chars_with_offsets(original);
    let (new, new_offsets) = chars_with_offsets(edit.replacement);
    let prefix = same_prefix(&old, &new);
    let suffix = same_suffix(&old[prefix..], &new[prefix..]);
    let old_end = old.len() - suffix;
    let new_end = new.len() - suffix;
    let old_middle = &old[prefix..old_end];
    let new_middle = &new[prefix..new_end];
    let old_styles: Vec<_> = old_offsets[..old.len()]
        .iter()
        .map(|offset| runs[run_at(runs, edit.range.start + offset)].style)
        .collect();

    // If all actual changed source text is already in one physical run,
    // replacing that middle directly cannot displace any other run's text.
    let one_middle_run = old_middle.is_empty()
        || run_at(runs, edit.range.start + old_offsets[prefix])
            == run_at(runs, edit.range.start + old_offsets[old_end] - 1);
    let lcs = if !one_middle_run && !old_middle.is_empty() && !new_middle.is_empty() {
        Some(Lcs::new(old_middle, new_middle, budget)?)
    } else {
        None
    };

    let mut equal: Vec<_> = (0..prefix).map(|i| (i, i)).collect();
    if let Some(lcs) = &lcs {
        equal.extend(lcs.matches(old_middle, new_middle, prefix));
    }
    equal.extend((0..suffix).map(|i| (old_end + i, new_end + i)));

    let mut new_styles = vec![0; new.len()];
    let mut slices = Vec::new();
    let (mut old_cursor, mut new_cursor) = (0, 0);
    for (i, j) in equal
        .into_iter()
        .chain(std::iter::once((old.len(), new.len())))
    {
        if i != old_cursor || j != new_cursor {
            let range =
                edit.range.start + old_offsets[old_cursor]..edit.range.start + old_offsets[i];
            let replacement = &edit.replacement[new_offsets[new_cursor]..new_offsets[j]];
            if !replacement.is_empty() {
                let run = anchor(runs, &range, &edit.range)?;
                new_styles[new_cursor..j].fill(runs[run].style);
            }
            slices.push(Edit { range, replacement });
        }
        if i < old.len() {
            new_styles[j] = old_styles[i];
        }
        old_cursor = i + 1;
        new_cursor = j + 1;
    }

    // Repeated text can overlap the equally valid common-prefix and
    // common-suffix anchors. Check the suffix-first anchoring as well so
    // e.g. a deletion from two identical words of different styles fails.
    let other_suffix = same_suffix(&old, &new);
    let other_prefix = same_prefix(
        &old[..old.len() - other_suffix],
        &new[..new.len() - other_suffix],
    );
    for (i, j) in (0..other_prefix).map(|i| (i, i)).chain(
        (0..other_suffix).map(|i| (old.len() - other_suffix + i, new.len() - other_suffix + i)),
    ) {
        ensure!(old_styles[i] == new_styles[j], "{AMBIGUOUS_STYLE}");
    }

    if let Some(lcs) = &lcs {
        lcs.check_styles(
            old_middle,
            new_middle,
            &old_styles[prefix..old_end],
            &new_styles[prefix..new_end],
        )?;
    }
    Ok(slices)
}

pub(super) fn render(
    xml: &str,
    nodes: &[Node<'_, '_>],
    edits: &[Edit<'_>],
    merge: bool,
    budget: &mut usize,
) -> Result<Vec<(Range<usize>, String)>> {
    let mut source = String::new();
    let mut runs = Vec::new();
    let mut styles = BTreeMap::new();
    for &node in nodes {
        let text = node.text().unwrap_or_default();
        if text.is_empty() {
            continue;
        }
        let properties = node.parent().and_then(|run| {
            run.children()
                .find(|child| w(*child, "rPr"))
                .filter(|child| child.children().any(|item| item.is_element()))
        });
        let key = properties.map(|properties| &xml[properties.range()]);
        let next_style = styles.len();
        let style = *styles.entry(key).or_insert(next_style);
        let start = source.len();
        source.push_str(text);
        runs.push(Run {
            node,
            start,
            end: source.len(),
            style,
        });
    }
    let mut patches = Patches::new();
    for edit in edits {
        // Merging uses its existing explicit source anchor, and one physical
        // run already provides a unique style for a literal replacement.
        let first = run_at(&runs, edit.range.start);
        let last = run_at(&runs, edit.range.end - 1);
        if merge || first == last {
            distribute(&runs, edit, &edit.range, &mut patches)?;
        } else {
            for slice in changed_slices(&source, edit, &runs, budget)? {
                distribute(&runs, &slice, &edit.range, &mut patches)?;
            }
        }
    }
    let mut result = Vec::new();
    for (index, changes) in patches {
        let node = runs[index].node;
        let old = node.text().unwrap_or_default();
        let new = replace_ranges(old, changes)?;
        if new != old {
            result.push((node.range(), rewrite_text_node(xml, node, &new)?));
        }
    }
    Ok(result)
}
