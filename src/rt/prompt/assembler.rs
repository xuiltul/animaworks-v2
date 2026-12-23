//! Section assembly and token-budget allocation (v1 `core/prompt/assembler.py`).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::OnceLock;

use regex::Regex;

use super::config::Config;
use super::entry::{BudgetGroup, Kind, SectionEntry, TrimFrom};
use super::tokens::estimate_tokens;

const MIN_SYSTEM_BUDGET: i64 = 2000;
const DEFAULT_RECALL_TARGET: i64 = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptBudget {
    pub target: i64,
    pub ceiling: i64,
}

fn group_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^group(\d+)_header$").expect("static group header regex"))
}

fn priming_block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?is)<priming\b[^>]*>.*?</priming>").expect("static priming block regex")
    })
}

fn priming_open_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)<priming\b[^>]*>").expect("static priming open regex"))
}

fn paragraph_split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n\s*\n").expect("static paragraph split regex"))
}

fn whitespace_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s+").expect("static whitespace regex"))
}

/// Shift H1 headings (`# text`) to H2 (`## text`) outside fenced code blocks.
pub fn normalize_headings(content: &str) -> String {
    let mut result = Vec::new();
    let mut in_code_block = false;
    for line in content.split('\n') {
        let stripped = line.trim_start();
        if stripped.starts_with("```") {
            in_code_block = !in_code_block;
        }
        let line_out =
            if !in_code_block && stripped.starts_with("# ") && !stripped.starts_with("## ") {
                let leading_len = line.len() - stripped.len();
                let leading = &line[..leading_len];
                format!("{leading}#{stripped}")
            } else {
                line.to_string()
            };
        result.push(line_out);
    }
    result.join("\n")
}

/// Join allocated sections using XML group/section boundary tags.
pub fn assemble_with_tags(allocated: &[SectionEntry]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current_group: Option<String> = None;
    let mut current_title = String::new();
    let mut current_sections: Vec<String> = Vec::new();

    fn flush_group(
        parts: &mut Vec<String>,
        current_group: &Option<String>,
        current_title: &str,
        current_sections: &[String],
    ) {
        if let Some(group) = current_group.as_deref()
            && !current_sections.is_empty()
        {
            parts.push(format!("<group_{group} title=\"{current_title}\">"));
            parts.extend(current_sections.iter().cloned());
            parts.push(format!("</group_{group}>"));
        }
    }

    for section in allocated {
        if let Some(caps) = group_header_re().captures(&section.id) {
            flush_group(
                &mut parts,
                &current_group,
                &current_title,
                &current_sections,
            );
            current_group = caps.get(1).map(|m| m.as_str().to_string());
            current_title = section.content.trim().to_string();
            current_sections = Vec::new();
        } else {
            let body = normalize_headings(&section.content);
            let rendered = format!("<section name=\"{}\">\n{body}\n</section>", section.id);
            if current_group.is_none() {
                parts.push(rendered);
            } else {
                current_sections.push(rendered);
            }
        }
    }
    flush_group(
        &mut parts,
        &current_group,
        &current_title,
        &current_sections,
    );
    parts.join("\n\n")
}

/// Compute the normal target and hard ceiling in tokens.
pub fn compute_system_budget(
    context_window: i64,
    system_budget: Option<i64>,
    config: &Config,
) -> PromptBudget {
    let target_tokens = config.prompt.system_prompt_target_tokens;
    let ceiling_pct = config.prompt.system_prompt_ceiling_pct;
    let ceiling = (((context_window.max(0)) as f64 * ceiling_pct) as i64).max(MIN_SYSTEM_BUDGET);
    let mut target = target_tokens.min(ceiling).max(MIN_SYSTEM_BUDGET);
    let mut ceiling = ceiling;
    if let Some(cap) = system_budget {
        let explicit_cap = cap.max(MIN_SYSTEM_BUDGET);
        target = target.min(explicit_cap);
        ceiling = ceiling.min(explicit_cap);
    }
    PromptBudget { target, ceiling }
}

/// Split elastic content into droppable paragraphs without splitting priming blocks.
pub fn split_content_items(content: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    let mut cursor = 0usize;
    for matched in priming_block_re().find_iter(content) {
        let prefix = &content[cursor..matched.start()];
        for part in paragraph_split_re().split(prefix) {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                items.push(trimmed.to_string());
            }
        }
        let block = matched.as_str().trim();
        if !block.is_empty() {
            items.push(block.to_string());
        }
        cursor = matched.end();
    }
    let suffix = &content[cursor..];
    for part in paragraph_split_re().split(suffix) {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            items.push(trimmed.to_string());
        }
    }
    items
}

fn entry_items(section: &SectionEntry) -> Vec<String> {
    if let Some(items) = &section.items {
        return items
            .iter()
            .map(|item| item.trim())
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect();
    }
    split_content_items(&section.content)
}

fn normalize_duplicate_key(paragraph: &str) -> String {
    let without_attributes = priming_open_re().replace_all(paragraph, "<priming>");
    let collapsed = whitespace_re().replace_all(&without_attributes, " ");
    collapsed.trim().to_string()
}

fn deduplicate_sections(sections: &[SectionEntry]) -> Vec<SectionEntry> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut deduplicated: Vec<SectionEntry> = Vec::with_capacity(sections.len());
    let mut removed_by_section: BTreeMap<String, usize> = BTreeMap::new();

    for section in sections {
        let removed_before = removed_by_section.get(&section.id).copied().unwrap_or(0);
        let source_items = entry_items(section);
        let mut kept_items: Vec<String> = Vec::new();
        for item in source_items {
            let key = normalize_duplicate_key(&item);
            let long_enough = key.chars().count() >= 80;
            let duplicate = long_enough && seen.contains(&key);
            if duplicate && section.kind == Kind::Elastic {
                *removed_by_section.entry(section.id.clone()).or_insert(0) += 1;
                continue;
            }
            kept_items.push(item);
            if long_enough {
                seen.insert(key);
            }
        }

        if section.kind == Kind::Elastic {
            let removed_here =
                removed_by_section.get(&section.id).copied().unwrap_or(0) > removed_before;
            let content = if removed_here {
                kept_items.join("\n\n")
            } else {
                section.content.clone()
            };
            let mut updated = section.clone();
            updated.content = content;
            updated.items = Some(kept_items);
            deduplicated.push(updated);
        } else {
            deduplicated.push(section.clone());
        }
    }
    deduplicated
}

fn matches_group(section: &SectionEntry, group: Option<BudgetGroup>) -> bool {
    match group {
        None => true,
        Some(g) => section.budget_group == g,
    }
}

/// Allocate whole elastic items while preserving section order.
pub fn allocate_sections(
    sections: &[SectionEntry],
    budget: PromptBudget,
    config: &Config,
) -> Vec<SectionEntry> {
    if sections.is_empty() {
        return Vec::new();
    }

    let prepared = deduplicate_sections(sections);
    let mut included_rigid: BTreeSet<usize> = prepared
        .iter()
        .enumerate()
        .filter_map(|(i, section)| match section.kind {
            Kind::Rigid => Some(i),
            Kind::Elastic => None,
        })
        .collect();
    let mut elastic_items: BTreeMap<usize, Vec<String>> = prepared
        .iter()
        .enumerate()
        .filter_map(|(i, section)| match section.kind {
            Kind::Elastic => Some((i, entry_items(section))),
            Kind::Rigid => None,
        })
        .collect();
    let mut trimmed_elastic_indices: BTreeSet<usize> = BTreeSet::new();

    let total_tokens = |group: Option<BudgetGroup>,
                        included_rigid: &BTreeSet<usize>,
                        elastic_items: &BTreeMap<usize, Vec<String>>|
     -> i64 {
        let rigid_cost: i64 = included_rigid
            .iter()
            .filter(|i| matches_group(&prepared[**i], group))
            .map(|i| estimate_tokens(&prepared[*i].content) as i64)
            .sum();
        let elastic_cost: i64 = elastic_items
            .iter()
            .filter(|(i, _)| matches_group(&prepared[**i], group))
            .map(|(_, items)| estimate_tokens(&items.join("\n\n")) as i64)
            .sum();
        rigid_cost + elastic_cost
    };

    let trim_elastic = |target: i64,
                        group: Option<BudgetGroup>,
                        included_rigid: &BTreeSet<usize>,
                        elastic_items: &mut BTreeMap<usize, Vec<String>>,
                        trimmed_elastic_indices: &mut BTreeSet<usize>| {
        for priority in (1..=4u8).rev() {
            while total_tokens(group, included_rigid, elastic_items) > target {
                let mut best: Option<(usize, usize)> = None; // (tokens, index)
                for (&i, items) in elastic_items.iter() {
                    if items.is_empty()
                        || prepared[i].priority != priority
                        || !matches_group(&prepared[i], group)
                    {
                        continue;
                    }
                    let tokens = estimate_tokens(&items.join("\n\n"));
                    let better = match best {
                        None => true,
                        Some((best_tokens, best_i)) => {
                            tokens > best_tokens || (tokens == best_tokens && i < best_i)
                        }
                    };
                    if better {
                        best = Some((tokens, i));
                    }
                }
                let Some((_, index)) = best else {
                    break;
                };
                let section = &prepared[index];
                let items = elastic_items
                    .get_mut(&index)
                    .expect("candidate elastic index exists");
                if section.trim_from == TrimFrom::Head {
                    items.remove(0);
                } else {
                    items.pop();
                }
                trimmed_elastic_indices.insert(index);
            }
        }
    };

    let mut recall_target = DEFAULT_RECALL_TARGET;
    if prepared
        .iter()
        .any(|section| section.budget_group == BudgetGroup::Recall)
    {
        let configured_target = config.priming.max_tokens;
        if configured_target >= 200 {
            recall_target = configured_target;
        }
    }
    trim_elastic(
        budget.target,
        Some(BudgetGroup::Framework),
        &included_rigid,
        &mut elastic_items,
        &mut trimmed_elastic_indices,
    );
    trim_elastic(
        recall_target.min(budget.ceiling).max(0),
        Some(BudgetGroup::Recall),
        &included_rigid,
        &mut elastic_items,
        &mut trimmed_elastic_indices,
    );

    for priority in (2..=4u8).rev() {
        if total_tokens(None, &included_rigid, &elastic_items) <= budget.ceiling {
            break;
        }
        let mut candidates: Vec<usize> = included_rigid
            .iter()
            .copied()
            .filter(|i| {
                prepared[*i].priority == priority && !group_header_re().is_match(&prepared[*i].id)
            })
            .collect();
        candidates.sort_by(|a, b| {
            let ta = estimate_tokens(&prepared[*a].content);
            let tb = estimate_tokens(&prepared[*b].content);
            tb.cmp(&ta).then_with(|| a.cmp(b))
        });
        for index in candidates {
            if total_tokens(None, &included_rigid, &elastic_items) <= budget.ceiling {
                break;
            }
            included_rigid.remove(&index);
        }
    }
    trim_elastic(
        budget.ceiling,
        None,
        &included_rigid,
        &mut elastic_items,
        &mut trimmed_elastic_indices,
    );

    let mut result: Vec<SectionEntry> = Vec::new();
    for (i, section) in prepared.iter().enumerate() {
        if included_rigid.contains(&i) {
            result.push(section.clone());
        } else if let Some(items) = elastic_items.get(&i)
            && !items.is_empty()
        {
            let content = if trimmed_elastic_indices.contains(&i) {
                items.join("\n\n")
            } else {
                section.content.clone()
            };
            let mut updated = section.clone();
            updated.content = content;
            updated.items = Some(items.clone());
            result.push(updated);
        }
    }
    result
}

/// Convenience wrapper matching v1 `_allocate_sections(sections, int)`.
pub fn allocate_sections_with_int(
    sections: &[SectionEntry],
    budget: i64,
    config: &Config,
) -> Vec<SectionEntry> {
    allocate_sections(
        sections,
        PromptBudget {
            target: budget,
            ceiling: budget,
        },
        config,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt::prompt::entry::Kind::{Elastic, Rigid};

    #[test]
    fn normalizes_h1_only_outside_fences() {
        let input = "# A\n  # B\n## C\n```\n# inside\n```\n# D";
        assert_eq!(
            normalize_headings(input),
            "## A\n  ## B\n## C\n```\n# inside\n```\n## D"
        );
    }

    #[test]
    fn assembles_groups_and_sections() {
        let mut header = SectionEntry::new("group1_header", 1, Rigid, " 1. Rules ");
        header.content = " 1. Rules ".to_string();
        let body = SectionEntry::new("identity", 1, Rigid, "# H1\nbody");
        let empty_group = SectionEntry::new("group2_header", 1, Rigid, "2. Self");
        let allocated = vec![header, body, empty_group];
        assert_eq!(
            assemble_with_tags(&allocated),
            "<group_1 title=\"1. Rules\">\n\n<section name=\"identity\">\n## H1\nbody\n</section>\n\n</group_1>"
        );
    }

    #[test]
    fn splits_priming_blocks_whole() {
        let content = "first para\n\n<priming source=\"a\" trust=\"mixed\">\nline1\n\nline2\n</priming>\n\nlast";
        let items = split_content_items(content);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0], "first para");
        assert!(items[1].starts_with("<priming source=\"a\""));
        assert!(items[1].ends_with("</priming>"));
        assert_eq!(items[2], "last");
    }

    #[test]
    fn deduplicates_long_elastic_paragraphs() {
        let body = "same recalled activity paragraph ".repeat(5);
        let sections = vec![
            SectionEntry::new(
                "first",
                2,
                Elastic,
                format!("<priming source=\"a\">{body}</priming>"),
            ),
            SectionEntry::new(
                "second",
                2,
                Elastic,
                format!("<priming source=\"b\">{body}</priming>"),
            ),
        ];
        let cfg = Config::default();
        let allocated = allocate_sections_with_int(&sections, 1000, &cfg);
        assert_eq!(allocated.len(), 1);
        assert_eq!(allocated[0].id, "first");
    }

    #[test]
    fn trims_elastic_by_priority_and_trims_head() {
        let cfg = Config::default();
        let sections = vec![
            SectionEntry::new("hdr", 1, Rigid, "# H"),
            SectionEntry::new("keep", 1, Elastic, "keep paragraph"),
            SectionEntry::new("low", 4, Elastic, "low one\n\nlow two\n\nlow three"),
        ];
        let mut sections = sections;
        sections[2].trim_from = TrimFrom::Head;
        let allocated = allocate_sections_with_int(&sections, 8, &cfg);
        let low = allocated.iter().find(|s| s.id == "low").unwrap();
        assert_eq!(low.items.as_deref(), Some(&["low three".to_string()][..]));
    }

    #[test]
    fn computes_budget_defaults_and_explicit_cap() {
        let cfg = Config::default();
        assert_eq!(
            compute_system_budget(128_000, None, &cfg),
            PromptBudget {
                target: 6000,
                ceiling: 44800
            }
        );
        assert_eq!(
            compute_system_budget(8000, None, &cfg),
            PromptBudget {
                target: 2800,
                ceiling: 2800
            }
        );
        assert_eq!(
            compute_system_budget(200_000, Some(1000), &cfg),
            PromptBudget {
                target: 2000,
                ceiling: 2000
            }
        );
    }

    #[test]
    fn rigid_eviction_only_at_ceiling_for_priorities_2_to_4() {
        let cfg = Config::default();
        let big = "x".repeat(1000); // 310 tokens
        let sections = vec![
            SectionEntry::new("group1_header", 2, Rigid, "# H"),
            SectionEntry::new("p1", 1, Rigid, big.clone()),
            SectionEntry::new("p2", 2, Rigid, big.clone()),
        ];
        let allocated = allocate_sections_with_int(&sections, 400, &cfg);
        let ids: Vec<_> = allocated.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["group1_header", "p1"]);
    }
}
