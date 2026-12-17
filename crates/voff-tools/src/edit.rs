//! Search/replace edits: each edit names the text it replaces.
//!
//! An edit's `old_text` must match the file exactly once. When it matches
//! nowhere exactly, one match that differs only in whitespace (indentation,
//! spaces between tokens, line breaks) is used instead. No match, several
//! matches, or two edits touching the same text are refused with a message
//! the model can act on; nothing is guessed.
use serde::{Deserialize, Serialize};
use std::ops::Range;
use thiserror::Error;

/// One search/replace block.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Edit {
    pub old_text: String,
    pub new_text: String,
}

/// Why a set of edits cannot be applied. Edits are numbered from 1.
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum EditError {
    #[error("the file does not exist; create it with a full replacement")]
    MissingFile,
    #[error("edit {0} has an empty old_text; quote the exact text to replace")]
    Empty(usize),
    #[error(
        "edit {0}: old_text was not found, not even with different whitespace; read the file again and quote its current text"
    )]
    NoMatch(usize),
    #[error(
        "edit {index}: old_text matches {count} places; include more surrounding lines so it matches exactly one"
    )]
    Ambiguous { index: usize, count: usize },
    #[error("edits {0} and {1} change overlapping text; merge them into one edit")]
    Overlap(usize, usize),
}

/// How an edit found its text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MatchKind {
    Exact,
    Whitespace,
}

fn exact_matches(text: &str, needle: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut start = 0;
    while let Some(offset) = text[start..].find(needle) {
        let at = start + offset;
        found.push(at..at + needle.len());
        start = at + 1;
        while !text.is_char_boundary(start) {
            start += 1;
        }
    }
    found
}

/// Byte ranges of the whitespace-separated tokens of `text`.
fn tokens(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut start = None;
    for (index, character) in text.char_indices() {
        match (character.is_whitespace(), start) {
            (true, Some(from)) => {
                found.push(from..index);
                start = None;
            }
            (false, None) => start = Some(index),
            _ => {}
        }
    }
    if let Some(from) = start {
        found.push(from..text.len());
    }
    found
}

/// Spans of `text` whose tokens equal the tokens of `needle`.
fn whitespace_matches(text: &str, needle: &str) -> Vec<Range<usize>> {
    let wanted = tokens(needle)
        .into_iter()
        .map(|range| &needle[range])
        .collect::<Vec<_>>();
    if wanted.is_empty() {
        return Vec::new();
    }
    let have = tokens(text);
    have.windows(wanted.len())
        .filter(|window| {
            window
                .iter()
                .zip(&wanted)
                .all(|(range, token)| &text[range.clone()] == *token)
        })
        .map(|window| window[0].start..window[window.len() - 1].end)
        .collect()
}

/// Locate one edit in `text`.
pub fn locate(
    text: &str,
    edit: &Edit,
    index: usize,
) -> Result<(Range<usize>, MatchKind), EditError> {
    if edit.old_text.trim().is_empty() {
        return Err(EditError::Empty(index));
    }
    let exact = exact_matches(text, &edit.old_text);
    match exact.len() {
        1 => return Ok((exact[0].clone(), MatchKind::Exact)),
        0 => {}
        count => return Err(EditError::Ambiguous { index, count }),
    }
    let near = whitespace_matches(text, &edit.old_text);
    match near.len() {
        1 => Ok((near[0].clone(), MatchKind::Whitespace)),
        0 => Err(EditError::NoMatch(index)),
        count => Err(EditError::Ambiguous { index, count }),
    }
}

/// Apply every edit to `text`. Each edit is located in the original text,
/// so edits are independent of their order; overlapping edits are refused.
pub fn apply_edits(text: &str, edits: &[Edit]) -> Result<(String, Vec<MatchKind>), EditError> {
    let mut located = Vec::with_capacity(edits.len());
    for (offset, edit) in edits.iter().enumerate() {
        let (range, kind) = locate(text, edit, offset + 1)?;
        located.push((offset + 1, range, kind, edit));
    }
    let mut ordered = located.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|(_, range, _, _)| range.start);
    for pair in ordered.windows(2) {
        let ((first, a, _, _), (second, b, _, _)) = (pair[0], pair[1]);
        if b.start < a.end {
            return Err(EditError::Overlap(
                (*first).min(*second),
                (*first).max(*second),
            ));
        }
    }
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0;
    for (_, range, _, edit) in &ordered {
        result.push_str(&text[cursor..range.start]);
        result.push_str(&edit.new_text);
        cursor = range.end;
    }
    result.push_str(&text[cursor..]);
    Ok((
        result,
        located.into_iter().map(|(_, _, kind, _)| kind).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(old: &str, new: &str) -> Edit {
        Edit {
            old_text: old.into(),
            new_text: new.into(),
        }
    }

    const SOURCE: &str =
        "function greet() {\n    const greeting = \"hello\";\n    console.log(greeting);\n}\n";

    #[test]
    fn golden_exact_match() {
        let (result, kinds) = apply_edits(SOURCE, &[edit("\"hello\"", "\"hi\"")]).unwrap();
        assert_eq!(
            result,
            "function greet() {\n    const greeting = \"hi\";\n    console.log(greeting);\n}\n"
        );
        assert_eq!(kinds, [MatchKind::Exact]);
    }

    #[test]
    fn golden_whitespace_different_match() {
        // Wrong indentation and a line break where the file has a space.
        let (result, kinds) = apply_edits(
            SOURCE,
            &[edit(
                "const greeting =\n\"hello\";\n  console.log(greeting);",
                "const greeting = \"hi\";\n    console.log(greeting);",
            )],
        )
        .unwrap();
        assert_eq!(
            result,
            "function greet() {\n    const greeting = \"hi\";\n    console.log(greeting);\n}\n"
        );
        assert_eq!(kinds, [MatchKind::Whitespace]);
    }

    #[test]
    fn golden_multiple_matches() {
        let error = apply_edits(SOURCE, &[edit("greeting", "salute")]).unwrap_err();
        assert_eq!(error, EditError::Ambiguous { index: 1, count: 2 });
        assert!(error.to_string().contains("matches 2 places"));
        // Several matches that differ only in whitespace are refused too.
        let text = "a  b\na b\n";
        assert_eq!(
            apply_edits(text, &[edit("a\tb", "c")]).unwrap_err(),
            EditError::Ambiguous { index: 1, count: 2 }
        );
    }

    #[test]
    fn golden_no_match() {
        let error = apply_edits(SOURCE, &[edit("\"howdy\"", "\"hi\"")]).unwrap_err();
        assert_eq!(error, EditError::NoMatch(1));
        assert!(error.to_string().contains("not found"));
        assert_eq!(
            apply_edits(SOURCE, &[edit("  ", "x")]).unwrap_err(),
            EditError::Empty(1)
        );
    }

    #[test]
    fn golden_conflict() {
        let error = apply_edits(
            SOURCE,
            &[
                edit("console.log(greeting);", "console.info(greeting);"),
                edit(
                    "const greeting = \"hello\";\n    console.log",
                    "const x = 1;\n    log",
                ),
            ],
        )
        .unwrap_err();
        assert_eq!(error, EditError::Overlap(1, 2));
    }

    #[test]
    fn independent_edits_apply_together_in_any_order() {
        let edits = [
            edit("console.log(greeting);", "console.info(greeting);"),
            edit("\"hello\"", "\"hi\""),
        ];
        let (result, _) = apply_edits(SOURCE, &edits).unwrap();
        assert_eq!(
            result,
            "function greet() {\n    const greeting = \"hi\";\n    console.info(greeting);\n}\n"
        );
    }
}
