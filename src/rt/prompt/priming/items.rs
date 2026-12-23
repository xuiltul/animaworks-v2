//! Item-level memory candidates used by the priming pipeline.
//! Ported from v1 `core/memory/priming/items.py`.

use crate::rt::prompt::tokens::estimate_tokens;

/// One indivisible block of priming memory.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryItem {
    pub source: String,
    pub key: String,
    pub text: String,
    pub ref_: String,
    pub updated: String,
    pub rank: f64,
}

impl MemoryItem {
    pub fn new(source: impl Into<String>, key: impl Into<String>, text: impl Into<String>) -> Self {
        MemoryItem {
            source: source.into(),
            key: key.into(),
            text: text.into(),
            ref_: String::new(),
            updated: String::new(),
            rank: 0.0,
        }
    }
}

/// Backward-compatible string result carrying its source items.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemizedMemory {
    pub text: String,
    pub items: Vec<MemoryItem>,
}

impl ItemizedMemory {
    pub fn new(text: impl Into<String>, items: impl IntoIterator<Item = MemoryItem>) -> Self {
        ItemizedMemory {
            text: text.into(),
            items: items.into_iter().collect(),
        }
    }
}

/// Render item blocks below an optional channel header.
pub fn render_items(items: &[MemoryItem], header: &str) -> String {
    let texts: Vec<&str> = items
        .iter()
        .filter(|item| !item.text.is_empty())
        .map(|item| item.text.as_str())
        .collect();
    if texts.is_empty() {
        return String::new();
    }
    let body = texts.join("\n");
    if header.is_empty() {
        body
    } else {
        format!("{header}\n{body}")
    }
}

/// Select whole items by rank and freshness without splitting a block.
pub fn select_within_budget(items: &[MemoryItem], max_tokens: usize) -> Vec<MemoryItem> {
    if max_tokens == 0 {
        return Vec::new();
    }
    let mut ordered: Vec<&MemoryItem> = items.iter().collect();
    ordered.sort_by(|a, b| {
        b.rank
            .partial_cmp(&a.rank)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| b.updated.cmp(&a.updated))
    });
    let mut selected: Vec<MemoryItem> = Vec::new();
    for item in ordered {
        let mut candidate_texts: Vec<&str> = selected.iter().map(|s| s.text.as_str()).collect();
        candidate_texts.push(item.text.as_str());
        let candidate = candidate_texts.join("\n");
        if estimate_tokens(&candidate) > max_tokens {
            continue;
        }
        selected.push(item.clone());
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_skips_empty_text_and_header() {
        let a = MemoryItem::new("s", "a", "alpha");
        let b = MemoryItem::new("s", "b", "");
        assert_eq!(render_items(&[a.clone(), b], "## H"), "## H\nalpha");
        assert_eq!(render_items(&[a], ""), "alpha");
        assert_eq!(render_items(&[MemoryItem::new("s", "c", "")], "## H"), "");
    }

    #[test]
    fn select_orders_by_rank_then_updated() {
        let mut a = MemoryItem::new("s", "a", "aaa");
        a.rank = 1.0;
        a.updated = "2026-01-01".to_string();
        let mut b = MemoryItem::new("s", "b", "bbb");
        b.rank = 2.0;
        b.updated = "2025-01-01".to_string();
        let mut c = MemoryItem::new("s", "c", "ccc");
        c.rank = 1.0;
        c.updated = "2026-02-01".to_string();
        let out = select_within_budget(&[a.clone(), b.clone(), c.clone()], 1000);
        assert_eq!(
            out.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(),
            vec!["b", "c", "a"]
        );
        assert!(select_within_budget(&[a], 0).is_empty());
    }
}
