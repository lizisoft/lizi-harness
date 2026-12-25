use lizi_protocol::{Message, Role};
use std::collections::{HashMap, HashSet};

pub(super) fn turn_groups(turns: &[Message]) -> impl Iterator<Item = (usize, &[Message])> {
    let mut remaining = turns;
    let mut offset = 0;
    std::iter::from_fn(move || {
        let head = remaining.first()?;
        let length = if head.role == Role::Assistant && !head.tool_calls.is_empty() {
            1 + remaining[1..]
                .iter()
                .take_while(|message| message.role == Role::Tool)
                .count()
        } else {
            1
        };
        let (group, rest) = remaining.split_at(length);
        let start = offset;
        offset += length;
        remaining = rest;
        Some((start, group))
    })
}

pub(super) fn boundary_at_or_before(turns: &[Message], requested: usize) -> usize {
    turn_groups(turns)
        .map(|(start, group)| start + group.len())
        .take_while(|end| *end <= requested)
        .last()
        .unwrap_or(0)
}

/// Project a whole tool group into the prompt. Extra responses are discarded.
/// If any declared call lacks a result, omit the whole group from this view.
pub(super) fn completed_group(group: &[Message]) -> Option<Vec<(usize, &Message)>> {
    let (paired, complete) = matched_group(group)?;
    complete.then_some(paired)
}

/// Match actual receipts even if an interrupted exchange is incomplete.
/// Only complete exchanges may be replayed as assistant/tool messages.
pub(super) fn matched_group(group: &[Message]) -> Option<(Vec<(usize, &Message)>, bool)> {
    let head = &group[0];
    if head.role == Role::Tool {
        return None;
    }
    if head.role != Role::Assistant || head.tool_calls.is_empty() {
        return Some((vec![(0, head)], true));
    }

    let expected: HashMap<_, _> = head
        .tool_calls
        .iter()
        .map(|call| (call.id.as_str(), call.name.as_str()))
        .collect();
    if expected.len() != head.tool_calls.len() || expected.contains_key("") {
        return None;
    }

    let mut seen = HashSet::with_capacity(expected.len());
    let mut paired = vec![(0, head)];
    for (index, result) in group.iter().enumerate().skip(1) {
        let Some(id) = result.tool_call_id.as_deref() else {
            continue;
        };
        let Some(&name) = expected.get(id) else {
            continue;
        };
        if result
            .tool_name
            .as_deref()
            .is_some_and(|actual| actual != name)
        {
            continue;
        }
        if seen.insert(id) {
            paired.push((index, result));
        }
    }
    Some((paired, seen.len() == expected.len()))
}
