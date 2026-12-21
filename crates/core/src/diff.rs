//! Safe comparison of text-like files between two snapshot versions.
//!
//! Format detection is content-based (valid UTF-8, no NUL bytes, low ratio of
//! disallowed control characters) plus a hard size limit; filename extension
//! alone is never trusted. Unsupported files produce a clear `Unsupported`
//! result instead of a misleading binary diff.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use similar::TextDiff;

use crate::error::Result;
use crate::manifest::Entry;
use crate::restore::{read_file_content, BlockReader};

/// Files larger than this are not diffed.
pub const MAX_DIFF_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Removed,
    Changed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValueChange {
    pub kind: ChangeKind,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum DiffOutcome {
    Text {
        unified_diff: String,
        identical: bool,
    },
    /// Structured comparison for JSON, CSV/TSV, and XML documents.
    Structured {
        format: String,
        changes: Vec<ValueChange>,
        summary: String,
        identical: bool,
    },
    Unsupported {
        reason: String,
    },
}

/// Heuristic text check on already size-limited bytes.
pub fn is_text_like(bytes: &[u8]) -> bool {
    if bytes.contains(&0) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let total = text.chars().count().max(1);
    let disallowed_controls = text
        .chars()
        .filter(|c| {
            let cp = *c as u32;
            (cp < 0x20 && !matches!(*c, '\t' | '\n' | '\r' | '\x0c')) || cp == 0x7f
        })
        .count();
    // Reject data where control characters make up a noticeable fraction.
    (disallowed_controls as f64) / (total as f64) < 0.01
}

/// Compare two file entries from (possibly different) snapshots.
///
/// `older_reader`/`newer_reader` are usually snapshot-scoped readers. The
/// comparison never modifies either snapshot.
pub fn diff_files(
    older_entry: &Entry,
    newer_entry: &Entry,
    older_reader: &dyn BlockReader,
    newer_reader: &dyn BlockReader,
    older_label: &str,
    newer_label: &str,
) -> Result<DiffOutcome> {
    let (older_size, newer_size) = match (older_entry, newer_entry) {
        (Entry::File { size: old_size, .. }, Entry::File { size: new_size, .. }) => {
            (*old_size, *new_size)
        }
        _ => {
            return Ok(DiffOutcome::Unsupported {
                reason: "comparison is only supported for regular files".to_string(),
            })
        }
    };
    if older_size > MAX_DIFF_BYTES || newer_size > MAX_DIFF_BYTES {
        return Ok(DiffOutcome::Unsupported {
            reason: format!(
                "file too large for text comparison (limit {MAX_DIFF_BYTES} bytes; old={older_size}, new={newer_size})"
            ),
        });
    }
    let older_bytes = read_file_content(older_reader, older_entry, Some(MAX_DIFF_BYTES))?;
    let newer_bytes = read_file_content(newer_reader, newer_entry, Some(MAX_DIFF_BYTES))?;
    if !is_text_like(&older_bytes) {
        return Ok(DiffOutcome::Unsupported {
            reason: format!("{} is not a supported text-like file", older_entry.path()),
        });
    }
    if !is_text_like(&newer_bytes) {
        return Ok(DiffOutcome::Unsupported {
            reason: format!("{} is not a supported text-like file", newer_entry.path()),
        });
    }
    let older_text = String::from_utf8(older_bytes.clone())
        .unwrap_or_else(|_| String::from_utf8_lossy(&older_bytes).into_owned());
    let newer_text = String::from_utf8(newer_bytes.clone())
        .unwrap_or_else(|_| String::from_utf8_lossy(&newer_bytes).into_owned());
    let identical = older_bytes == newer_bytes;
    if !identical {
        let old_trim = older_text.trim_start();
        let new_trim = newer_text.trim_start();
        if (old_trim.starts_with('{') || old_trim.starts_with('['))
            && (new_trim.starts_with('{') || new_trim.starts_with('['))
        {
            if let (Ok(old_json), Ok(new_json)) = (
                serde_json::from_str::<Value>(&older_text),
                serde_json::from_str::<Value>(&newer_text),
            ) {
                let mut changes = Vec::new();
                diff_json_values(&old_json, &new_json, "$", &mut changes);
                let summary = structured_summary("json", &changes, false);
                return Ok(DiffOutcome::Structured {
                    format: "json".to_string(),
                    changes,
                    summary,
                    identical: false,
                });
            }
        }
        let path_lower = older_entry.path().to_ascii_lowercase();
        if path_lower.ends_with(".csv") || path_lower.ends_with(".tsv") {
            let delimiter = if path_lower.ends_with(".tsv") {
                '\t'
            } else {
                ','
            };
            if let (Ok(old_rows), Ok(new_rows)) = (
                parse_delimited(&older_text, delimiter),
                parse_delimited(&newer_text, delimiter),
            ) {
                let mut changes = Vec::new();
                diff_csv_rows(&old_rows, &new_rows, &mut changes);
                let summary = structured_summary(
                    if delimiter == '\t' { "tsv" } else { "csv" },
                    &changes,
                    false,
                );
                return Ok(DiffOutcome::Structured {
                    format: if delimiter == '\t' { "tsv" } else { "csv" }.to_string(),
                    changes,
                    summary,
                    identical: false,
                });
            }
        }
        if (old_trim.starts_with('<') && new_trim.starts_with('<')) || path_lower.ends_with(".xml")
        {
            if let (Ok(old_xml), Ok(new_xml)) =
                (parse_xml_map(&older_text), parse_xml_map(&newer_text))
            {
                let mut changes = Vec::new();
                diff_maps(&old_xml, &new_xml, &mut changes);
                let summary = structured_summary("xml", &changes, false);
                return Ok(DiffOutcome::Structured {
                    format: "xml".to_string(),
                    changes,
                    summary,
                    identical: false,
                });
            }
        }
    }
    let unified_diff = TextDiff::from_lines(&older_text, &newer_text)
        .unified_diff()
        .context_radius(3)
        .header(older_label, newer_label)
        .to_string();
    Ok(DiffOutcome::Text {
        unified_diff,
        identical,
    })
}

fn json_value_text(value: &Value) -> String {
    let text = match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let compact: String = text.chars().take(160).collect();
    if text.chars().count() > 160 {
        format!("{compact}…")
    } else {
        compact
    }
}

fn json_child_path(parent: &str, key: &str) -> String {
    let simple = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if simple {
        if parent == "$" {
            format!("$.{key}")
        } else {
            format!("{parent}.{key}")
        }
    } else if parent == "$" {
        format!("$[{key:?}]")
    } else {
        format!("{parent}[{key:?}]")
    }
}

fn diff_json_values(old: &Value, new: &Value, path: &str, changes: &mut Vec<ValueChange>) {
    match (old, new) {
        (Value::Object(old_map), Value::Object(new_map)) => {
            let mut keys: Vec<&String> = old_map.keys().chain(new_map.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let child = json_child_path(path, key);
                match (old_map.get(key), new_map.get(key)) {
                    (Some(a), Some(b)) => diff_json_values(a, b, &child, changes),
                    (Some(a), None) => changes.push(ValueChange {
                        kind: ChangeKind::Removed,
                        path: child,
                        old: Some(json_value_text(a)),
                        new: None,
                    }),
                    (None, Some(b)) => changes.push(ValueChange {
                        kind: ChangeKind::Added,
                        path: child,
                        old: None,
                        new: Some(json_value_text(b)),
                    }),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(old_arr), Value::Array(new_arr)) => {
            let max_len = old_arr.len().max(new_arr.len());
            for idx in 0..max_len {
                let child = format!("{path}[{idx}]");
                match (old_arr.get(idx), new_arr.get(idx)) {
                    (Some(a), Some(b)) => diff_json_values(a, b, &child, changes),
                    (Some(a), None) => changes.push(ValueChange {
                        kind: ChangeKind::Removed,
                        path: child,
                        old: Some(json_value_text(a)),
                        new: None,
                    }),
                    (None, Some(b)) => changes.push(ValueChange {
                        kind: ChangeKind::Added,
                        path: child,
                        old: None,
                        new: Some(json_value_text(b)),
                    }),
                    (None, None) => {}
                }
            }
        }
        (a, b) if a != b => changes.push(ValueChange {
            kind: ChangeKind::Changed,
            path: path.to_string(),
            old: Some(json_value_text(a)),
            new: Some(json_value_text(b)),
        }),
        _ => {}
    }
}

fn parse_delimited(text: &str, delimiter: char) -> std::result::Result<Vec<Vec<String>>, String> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut in_quotes = false;
    let mut field_started = false;
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
        } else if ch == '"' && field.is_empty() && !field_started {
            in_quotes = true;
            field_started = true;
        } else if ch == delimiter {
            row.push(std::mem::take(&mut field));
            field_started = false;
        } else if ch == '\n' || ch == '\r' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            row.push(std::mem::take(&mut field));
            field_started = false;
            if !(row.len() == 1 && row[0].is_empty()) {
                rows.push(std::mem::take(&mut row));
            } else {
                row.clear();
            }
        } else {
            field.push(ch);
            field_started = true;
        }
    }
    if in_quotes {
        return Err("unterminated quoted CSV field".to_string());
    }
    if field_started || !row.is_empty() || !field.is_empty() {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

fn diff_csv_rows(old: &[Vec<String>], new: &[Vec<String>], changes: &mut Vec<ValueChange>) {
    if old.is_empty() || new.is_empty() {
        if old.is_empty() != new.is_empty() {
            changes.push(ValueChange {
                kind: if old.is_empty() {
                    ChangeKind::Added
                } else {
                    ChangeKind::Removed
                },
                path: "rows".to_string(),
                old: if old.is_empty() {
                    None
                } else {
                    Some(format!("{} row(s)", old.len()))
                },
                new: if new.is_empty() {
                    None
                } else {
                    Some(format!("{} row(s)", new.len()))
                },
            });
        }
        return;
    }
    let old_headers = &old[0];
    let new_headers = &new[0];
    let mut columns: Vec<&String> = old_headers.iter().chain(new_headers.iter()).collect();
    columns.sort();
    columns.dedup();
    for column in columns {
        let old_idx = old_headers.iter().position(|h| h == column);
        let new_idx = new_headers.iter().position(|h| h == column);
        match (old_idx, new_idx) {
            (None, Some(_)) => changes.push(ValueChange {
                kind: ChangeKind::Added,
                path: format!("columns.{column}"),
                old: None,
                new: Some("column added".to_string()),
            }),
            (Some(_), None) => changes.push(ValueChange {
                kind: ChangeKind::Removed,
                path: format!("columns.{column}"),
                old: Some("column removed".to_string()),
                new: None,
            }),
            (Some(old_col), Some(new_col)) => {
                let row_count = old.len().max(new.len());
                for row_idx in 1..row_count {
                    let old_row = old.get(row_idx);
                    let new_row = new.get(row_idx);
                    let row_label = match (old_row, new_row) {
                        (Some(r), _) if !r.is_empty() => {
                            format!("rows[{row_idx}] ({}={})", old_headers[0], r[0])
                        }
                        (_, Some(r)) if !r.is_empty() => {
                            format!("rows[{row_idx}] ({}={})", new_headers[0], r[0])
                        }
                        _ => format!("rows[{row_idx}]"),
                    };
                    match (old_row, new_row) {
                        (Some(a), Some(b)) => {
                            let old_val = a.get(old_col).cloned().unwrap_or_default();
                            let new_val = b.get(new_col).cloned().unwrap_or_default();
                            if old_val != new_val {
                                changes.push(ValueChange {
                                    kind: ChangeKind::Changed,
                                    path: format!("{row_label}.{column}"),
                                    old: Some(old_val),
                                    new: Some(new_val),
                                });
                            }
                        }
                        (Some(a), None) => changes.push(ValueChange {
                            kind: ChangeKind::Removed,
                            path: format!("rows[{row_idx}]"),
                            old: Some(a.join(", ")),
                            new: None,
                        }),
                        (None, Some(b)) => changes.push(ValueChange {
                            kind: ChangeKind::Added,
                            path: format!("rows[{row_idx}]"),
                            old: None,
                            new: Some(b.join(", ")),
                        }),
                        (None, None) => {}
                    }
                }
            }
            (None, None) => {}
        }
    }
}

fn decode_xml_entities(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn parse_xml_map(text: &str) -> std::result::Result<BTreeMap<String, String>, String> {
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    let mut stack: Vec<String> = Vec::new();
    let mut sibling_counts: HashMap<String, HashMap<String, usize>> = HashMap::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'<' {
                i += 1;
            }
            let raw = &text[start..i];
            if !stack.is_empty() {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    let path = format!("{}/text()", stack.last().unwrap());
                    let decoded = decode_xml_entities(trimmed);
                    map.entry(path)
                        .and_modify(|v| {
                            v.push(' ');
                            v.push_str(&decoded);
                        })
                        .or_insert(decoded);
                }
            } else if !raw.trim().is_empty() {
                return Err("unexpected text outside XML root element".to_string());
            }
            continue;
        }
        if text[i..].starts_with("<!--") {
            let end = text[i..]
                .find("-->")
                .ok_or_else(|| "unterminated XML comment".to_string())?;
            i += end + 3;
            continue;
        }
        if text[i..].starts_with("<![CDATA[") {
            let end = text[i..]
                .find("]]>")
                .ok_or_else(|| "unterminated XML CDATA".to_string())?;
            let data = &text[i + 9..i + end];
            if stack.is_empty() {
                return Err("CDATA outside XML root element".to_string());
            }
            let path = format!("{}/text()", stack.last().unwrap());
            map.entry(path)
                .and_modify(|v| v.push_str(data))
                .or_insert_with(|| data.to_string());
            i += end + 3;
            continue;
        }
        if text[i..].starts_with("<?") {
            let end = text[i..]
                .find("?>")
                .ok_or_else(|| "unterminated XML processing instruction".to_string())?;
            i += end + 2;
            continue;
        }
        if text[i..].starts_with("<!") {
            let end = text[i..]
                .find('>')
                .ok_or_else(|| "unterminated XML declaration".to_string())?;
            i += end + 1;
            continue;
        }
        let end = text[i..]
            .find('>')
            .ok_or_else(|| "unterminated XML tag".to_string())?;
        let inner = &text[i + 1..i + end];
        i += end + 1;
        if let Some(rest) = inner.strip_prefix('/') {
            let name = rest.trim();
            let Some(top) = stack.pop() else {
                return Err(format!("unexpected closing tag </{name}>"));
            };
            let actual_name = top
                .rsplit('/')
                .next()
                .unwrap_or("")
                .split('[')
                .next()
                .unwrap_or("");
            if actual_name != name {
                return Err(format!(
                    "mismatched closing tag </{name}> for <{actual_name}>"
                ));
            }
            continue;
        }
        let self_closing = inner.trim_end().ends_with('/');
        let body = inner.trim().trim_end_matches('/').trim();
        let mut chars = body.char_indices();
        let name_end = chars
            .find(|(_, c)| c.is_whitespace())
            .map(|(idx, _)| idx)
            .unwrap_or(body.len());
        let name = &body[..name_end];
        if name.is_empty() {
            return Err("empty XML element name".to_string());
        }
        let parent = stack.last().cloned().unwrap_or_default();
        let counts = sibling_counts.entry(parent.clone()).or_default();
        let count = counts.entry(name.to_string()).or_insert(0);
        *count += 1;
        let path = format!("{parent}/{name}[{count}]");
        let attrs_text = body[name_end..].trim();
        for attr in parse_xml_attributes(attrs_text)? {
            map.insert(
                format!("{path}/@{attr_name}", attr_name = attr.0),
                decode_xml_entities(&attr.1),
            );
        }
        if self_closing {
            map.entry(path).or_default();
        } else {
            map.entry(path.clone()).or_default();
            stack.push(path);
        }
    }
    if !stack.is_empty() {
        return Err(format!("unclosed XML element <{}>", stack.last().unwrap()));
    }
    Ok(map)
}

fn parse_xml_attributes(text: &str) -> std::result::Result<Vec<(String, String)>, String> {
    let mut attrs = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        let name = text[name_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            return Err(format!("malformed XML attribute {name:?}"));
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            return Err(format!("XML attribute {name:?} is not quoted"));
        }
        let quote = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        if i >= bytes.len() {
            return Err(format!("unterminated XML attribute {name:?}"));
        }
        let value = text[val_start..i].to_string();
        i += 1;
        attrs.push((name, value));
    }
    Ok(attrs)
}

fn diff_maps(
    old: &BTreeMap<String, String>,
    new: &BTreeMap<String, String>,
    changes: &mut Vec<ValueChange>,
) {
    let mut keys: Vec<&String> = old.keys().chain(new.keys()).collect();
    keys.sort();
    keys.dedup();
    for key in keys {
        match (old.get(key), new.get(key)) {
            (Some(a), Some(b)) if a != b => changes.push(ValueChange {
                kind: ChangeKind::Changed,
                path: key.clone(),
                old: Some(a.clone()),
                new: Some(b.clone()),
            }),
            (Some(a), None) => changes.push(ValueChange {
                kind: ChangeKind::Removed,
                path: key.clone(),
                old: Some(a.clone()),
                new: None,
            }),
            (None, Some(b)) => changes.push(ValueChange {
                kind: ChangeKind::Added,
                path: key.clone(),
                old: None,
                new: Some(b.clone()),
            }),
            _ => {}
        }
    }
}

fn structured_summary(format: &str, changes: &[ValueChange], identical: bool) -> String {
    if identical {
        return format!("{format}: documents are identical\n");
    }
    let mut out = format!("{format}: {} change(s)\n", changes.len());
    const LIMIT: usize = 200;
    for change in changes.iter().take(LIMIT) {
        let marker = match change.kind {
            ChangeKind::Added => "+",
            ChangeKind::Removed => "-",
            ChangeKind::Changed => "~",
        };
        out.push_str(marker);
        out.push(' ');
        out.push_str(&change.path);
        if let Some(old) = &change.old {
            out.push_str(&format!(": {old:?}"));
        }
        if let Some(new) = &change.new {
            out.push_str(&format!(" -> {new:?}"));
        }
        out.push('\n');
    }
    if changes.len() > LIMIT {
        out.push_str(&format!(
            "... and {} more change(s)\n",
            changes.len() - LIMIT
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::sha256_hex;
    use crate::manifest::BlockRef;

    struct BytesReader(Vec<u8>);

    impl BlockReader for BytesReader {
        fn get_block(&self, hash: &str) -> Result<Vec<u8>> {
            let actual = sha256_hex(&self.0);
            if actual != hash {
                return Err(crate::Error::HashMismatch {
                    what: "block".to_string(),
                    expected: hash.to_string(),
                    actual,
                });
            }
            Ok(self.0.clone())
        }
    }

    fn file_entry(path: &str, content: &[u8]) -> Entry {
        Entry::File {
            path: path.to_string(),
            size: content.len() as u64,
            content_hash: sha256_hex(content),
            blocks: vec![BlockRef {
                hash: sha256_hex(content),
                size: content.len() as u64,
            }],
            mode: None,
            mtime: None,
        }
    }

    #[test]
    fn text_detection() {
        assert!(is_text_like(b"hello\nworld\n"));
        assert!(is_text_like("unicode: \u{00e9}\u{4e16}\n".as_bytes()));
        assert!(!is_text_like(b"hello\0world"));
        assert!(!is_text_like(&[0xff, 0xfe, 0xfd]));
        assert!(!is_text_like(&[1u8; 1024]));
    }

    #[test]
    fn produces_unified_diff_for_text() {
        let old = b"line one\nline two\nline three\n";
        let new = b"line one\nline 2\nline three\n";
        let old_entry = file_entry("a.txt", old);
        let new_entry = file_entry("a.txt", new);
        let outcome = diff_files(
            &old_entry,
            &new_entry,
            &BytesReader(old.to_vec()),
            &BytesReader(new.to_vec()),
            "old",
            "new",
        )
        .unwrap();
        match outcome {
            DiffOutcome::Text {
                unified_diff,
                identical,
            } => {
                assert!(!identical);
                assert!(unified_diff.contains("-line two"));
                assert!(unified_diff.contains("+line 2"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn rejects_binary_and_large_files_without_failing() {
        let old = file_entry("image.bin", &[0x89, b'P', b'N', b'G', 0, 1, 2]);
        let new = file_entry("image.bin", &[0x89, b'P', b'N', b'G', 0, 3, 4]);
        let outcome = diff_files(
            &old,
            &new,
            &BytesReader(vec![0x89, b'P', b'N', b'G', 0, 1, 2]),
            &BytesReader(vec![0x89, b'P', b'N', b'G', 0, 3, 4]),
            "old",
            "new",
        )
        .unwrap();
        assert!(matches!(outcome, DiffOutcome::Unsupported { .. }));

        let big_old = vec![b'a'; (MAX_DIFF_BYTES + 1) as usize];
        let old_entry = file_entry("big.txt", &big_old);
        let outcome = diff_files(
            &old_entry,
            &old_entry,
            &BytesReader(vec![]),
            &BytesReader(vec![]),
            "old",
            "new",
        )
        .unwrap();
        assert!(matches!(outcome, DiffOutcome::Unsupported { .. }));
    }

    #[test]
    fn identical_files_report_identical() {
        let content = b"same\n";
        let entry = file_entry("a.txt", content);
        let outcome = diff_files(
            &entry,
            &entry,
            &BytesReader(content.to_vec()),
            &BytesReader(content.to_vec()),
            "old",
            "new",
        )
        .unwrap();
        match outcome {
            DiffOutcome::Text { identical, .. } => assert!(identical),
            other => panic!("unexpected {other:?}"),
        }
    }

    fn structured(entry_path: &str, old: &[u8], new: &[u8]) -> DiffOutcome {
        let old_entry = file_entry(entry_path, old);
        let new_entry = file_entry(entry_path, new);
        diff_files(
            &old_entry,
            &new_entry,
            &BytesReader(old.to_vec()),
            &BytesReader(new.to_vec()),
            "old",
            "new",
        )
        .unwrap()
    }

    #[test]
    fn json_diff_reports_structured_changes() {
        let old = br#"{"name":"a","count":1,"tags":["x","y"],"removed":true}"#;
        let new = br#"{"name":"b","count":1,"tags":["x","z","w"],"added":[1]}"#;
        let outcome = structured("data.json", old, new);
        match outcome {
            DiffOutcome::Structured {
                format,
                changes,
                summary,
                identical,
            } => {
                assert_eq!(format, "json");
                assert!(!identical);
                assert!(changes.iter().any(|c| c.path == "$.name"
                    && c.kind == ChangeKind::Changed
                    && c.old.as_deref() == Some("a")
                    && c.new.as_deref() == Some("b")));
                assert!(changes
                    .iter()
                    .any(|c| c.path == "$.tags[1]" && c.new.as_deref() == Some("z")));
                assert!(changes
                    .iter()
                    .any(|c| c.path == "$.tags[2]" && c.kind == ChangeKind::Added));
                assert!(changes
                    .iter()
                    .any(|c| c.path == "$.removed" && c.kind == ChangeKind::Removed));
                assert!(changes
                    .iter()
                    .any(|c| c.path == "$.added" && c.kind == ChangeKind::Added));
                assert!(summary.contains("json:"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn csv_diff_handles_quotes_and_reports_cell_changes() {
        let old = b"id,name,note\n1,Alice,\"hello, world\"\n2,Bob,ok\n";
        let new = b"id,name,note\n1,Alice,\"hello, world\"\n2,Robert,ok\n3,Cara,new\n";
        let outcome = structured("table.csv", old, new);
        match outcome {
            DiffOutcome::Structured {
                format, changes, ..
            } => {
                assert_eq!(format, "csv");
                assert!(changes.iter().any(|c| c.path.contains("rows[2]")
                    && c.path.ends_with(".name")
                    && c.old.as_deref() == Some("Bob")
                    && c.new.as_deref() == Some("Robert")));
                assert!(changes
                    .iter()
                    .any(|c| c.path == "rows[3]" && c.kind == ChangeKind::Added));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn xml_diff_reports_element_and_attribute_changes() {
        let old = br#"<root><item id="1">old</item><gone/><item id="2"/></root>"#;
        let new = br#"<root><item id="1">new</item><item id="2" extra="yes"/><added/></root>"#;
        let outcome = structured("doc.xml", old, new);
        match outcome {
            DiffOutcome::Structured {
                format, changes, ..
            } => {
                assert_eq!(format, "xml");
                assert!(changes.iter().any(|c| c.path.ends_with("/item[1]/text()")
                    && c.kind == ChangeKind::Changed
                    && c.old.as_deref() == Some("old")
                    && c.new.as_deref() == Some("new")));
                assert!(changes
                    .iter()
                    .any(|c| c.path.ends_with("/item[2]/@extra") && c.kind == ChangeKind::Added));
                assert!(changes
                    .iter()
                    .any(|c| c.path.contains("/gone[1]") && c.kind == ChangeKind::Removed));
                assert!(changes
                    .iter()
                    .any(|c| c.path.contains("/added[1]") && c.kind == ChangeKind::Added));
            }
            other => panic!("unexpected {other:?}"),
        }
        // Malformed XML falls back to a text diff rather than failing.
        let outcome = structured("doc.xml", b"<root><a></root>", b"<root><b></root>");
        assert!(matches!(outcome, DiffOutcome::Text { .. }));
    }
}
