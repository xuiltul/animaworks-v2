//! Prompt section entry shared by the builders and the assembler
//! (v1 `core/prompt/assembler.py` `SectionEntry`).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Rigid,
    Elastic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimFrom {
    Head,
    Tail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetGroup {
    Framework,
    Recall,
}

/// One prompt section with its budget metadata. `priority`: 1 mandatory, 2 important,
/// 3 nice-to-have, 4 optional. Ids like `group3_header` open `<group_3>` tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionEntry {
    pub id: String,
    pub priority: u8,
    pub kind: Kind,
    pub content: String,
    pub items: Option<Vec<String>>,
    pub trim_from: TrimFrom,
    pub budget_group: BudgetGroup,
}

impl SectionEntry {
    /// v1 defaults: `items=None`, `trim_from="tail"`, `budget_group="framework"`.
    pub fn new(id: &str, priority: u8, kind: Kind, content: impl Into<String>) -> Self {
        SectionEntry {
            id: id.to_string(),
            priority,
            kind,
            content: content.into(),
            items: None,
            trim_from: TrimFrom::Tail,
            budget_group: BudgetGroup::Framework,
        }
    }
}
