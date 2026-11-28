use std::fmt;

use crate::UiNode;

/// Single predicate term in a Tier 1 selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectorTerm {
    /// Exact match on `UiNode.id`.
    Id(String),
    /// Exact match on `UiNode.param_id`.
    Param(String),
    /// Case-insensitive exact match on `UiNode.role`.
    Role(String),
    /// Case-insensitive substring match on `UiNode.text`.
    Text(String),
}

/// Parsed semantic UI selector (e.g., `param:f1_cutoff`, `role:button&text:INIT[0]`, `mod_src:modseq1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    pub raw: String,
    pub terms: Vec<SelectorTerm>,
    pub index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectorError {
    InvalidSyntax(String),
    NotFound {
        selector: String,
    },
    IndexOutOfRange {
        selector: String,
        index: usize,
        matched: usize,
    },
    Ambiguous {
        selector: String,
        matched_ids: Vec<String>,
    },
}

impl fmt::Display for SelectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SelectorError::InvalidSyntax(msg) => write!(f, "invalid UI selector: {msg}"),
            SelectorError::NotFound { selector } => {
                write!(f, "UI selector '{selector}' matched no nodes")
            }
            SelectorError::IndexOutOfRange {
                selector,
                index,
                matched,
            } => write!(
                f,
                "UI selector '{selector}' index [{index}] out of range (matched {matched} nodes)"
            ),
            SelectorError::Ambiguous {
                selector,
                matched_ids,
            } => write!(
                f,
                "UI selector '{selector}' matched {} nodes ({}); narrow the selector or append [N]",
                matched_ids.len(),
                matched_ids.join(", ")
            ),
        }
    }
}

impl std::error::Error for SelectorError {}

impl Selector {
    /// Parse a selector string.
    ///
    /// Grammar:
    /// - `<term>(&<term>)*([<index>])?`
    /// - Each `<term>` is one of:
    ///   - `id:<value>` or `#<value>` (exact match on `node.id`)
    ///   - `param:<value>` (exact match on `node.param_id`)
    ///   - `role:<value>` (case-insensitive exact match on `node.role`)
    ///   - `text:<value>` (case-insensitive substring match on `node.text`)
    ///   - Bare string (including colon-namespaced IDs like `mod_src:modseq1`): treated as `id:<raw>`
    pub fn parse(input: &str) -> Result<Self, SelectorError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(SelectorError::InvalidSyntax(
                "selector cannot be empty".into(),
            ));
        }

        let (body, index) = if let Some(open) = trimmed.rfind('[') {
            if trimmed.ends_with(']') {
                let idx_str = &trimmed[open + 1..trimmed.len() - 1];
                let idx = idx_str.parse::<usize>().map_err(|_| {
                    SelectorError::InvalidSyntax(format!("invalid index '[{idx_str}]'"))
                })?;
                (&trimmed[..open], Some(idx))
            } else {
                (trimmed, None)
            }
        } else {
            (trimmed, None)
        };

        let mut terms = Vec::new();
        for part in body.split('&') {
            let p = part.trim();
            if p.is_empty() {
                return Err(SelectorError::InvalidSyntax(format!(
                    "empty predicate in '{input}'"
                )));
            }
            if let Some(id_val) = p.strip_prefix('#') {
                if id_val.is_empty() {
                    return Err(SelectorError::InvalidSyntax("empty id after '#'".into()));
                }
                terms.push(SelectorTerm::Id(id_val.to_string()));
            } else if let Some((prefix, val)) = p.split_once(':') {
                let val = val.trim();
                if val.is_empty() {
                    return Err(SelectorError::InvalidSyntax(format!(
                        "empty value after '{prefix}:'"
                    )));
                }
                match prefix.trim().to_ascii_lowercase().as_str() {
                    "id" => terms.push(SelectorTerm::Id(val.to_string())),
                    "param" => terms.push(SelectorTerm::Param(val.to_string())),
                    "role" => terms.push(SelectorTerm::Role(val.to_ascii_lowercase())),
                    "text" => terms.push(SelectorTerm::Text(val.to_ascii_lowercase())),
                    // Colon-namespaced bare ID (e.g. `mod_src:modseq1`)
                    _ => terms.push(SelectorTerm::Id(p.to_string())),
                }
            } else {
                terms.push(SelectorTerm::Id(p.to_string()));
            }
        }

        Ok(Self {
            raw: trimmed.to_string(),
            terms,
            index,
        })
    }

    pub fn matches_node(&self, node: &UiNode) -> bool {
        self.terms.iter().all(|term| match term {
            SelectorTerm::Id(id) => node.id == *id,
            SelectorTerm::Param(pid) => node.param_id.as_deref() == Some(pid.as_str()),
            SelectorTerm::Role(role) => node.role.eq_ignore_ascii_case(role),
            SelectorTerm::Text(needle) => node
                .text
                .as_deref()
                .is_some_and(|t| t.to_ascii_lowercase().contains(needle)),
        })
    }

    /// Return all nodes matching this selector (applying `[N]` if specified).
    pub fn select_matches<'a>(&self, nodes: &'a [UiNode]) -> Vec<&'a UiNode> {
        let all: Vec<&'a UiNode> = nodes.iter().filter(|n| self.matches_node(n)).collect();
        if let Some(idx) = self.index {
            all.get(idx).copied().into_iter().collect()
        } else {
            all
        }
    }

    /// Resolve this selector to exactly one node, returning `Ambiguous` if >1 nodes match
    /// and no `[N]` index was specified.
    pub fn select_unique<'a>(&self, nodes: &'a [UiNode]) -> Result<&'a UiNode, SelectorError> {
        let all: Vec<&'a UiNode> = nodes.iter().filter(|n| self.matches_node(n)).collect();
        if let Some(idx) = self.index {
            return all.get(idx).copied().ok_or(SelectorError::IndexOutOfRange {
                selector: self.raw.clone(),
                index: idx,
                matched: all.len(),
            });
        }
        match all.len() {
            0 => Err(SelectorError::NotFound {
                selector: self.raw.clone(),
            }),
            1 => Ok(all[0]),
            _ => Err(SelectorError::Ambiguous {
                selector: self.raw.clone(),
                matched_ids: all
                    .iter()
                    .take(8)
                    .map(|n| format!("{} ({})", n.id, n.role))
                    .collect(),
            }),
        }
    }
}
