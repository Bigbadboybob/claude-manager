//! Construct a separate Claude resume source without changing its lineage.
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    #[serde(rename = "type")]
    kind: Option<String>,
    message_id: Option<String>,
    uuid: Option<String>,
    parent_uuid: Option<String>,
    logical_parent_uuid: Option<String>,
    subtype: Option<String>,
    compact_metadata: Option<CompactMetadata>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompactMetadata {
    preserved_messages: Option<Preserved>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Preserved {
    anchor_uuid: Option<String>,
    #[serde(default)]
    uuids: Vec<String>,
    #[serde(default)]
    all_uuids: Vec<String>,
}

#[derive(Clone)]
struct Links { parent: Option<String>, logical: Option<String> }

// Refuse unusually large inputs rather than risking the daemon's memory.
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ROWS: u64 = 1_000_000;
const MAX_INDEX_BYTES: usize = 256 * 1024 * 1024;

#[derive(Clone, Copy)]
struct Limits { line: u64, rows: u64, index: usize }
const LIMITS: Limits = Limits { line: MAX_LINE_BYTES, rows: MAX_ROWS, index: MAX_INDEX_BYTES };

/// A structural refusal is safe to fall back from; an I/O failure is not
/// silently treated as proof of an equivalent trim.
#[derive(Debug)]
pub(crate) enum TrimError { NoBoundary, Malformed(String), Io(io::Error) }
impl From<io::Error> for TrimError { fn from(e: io::Error) -> Self { Self::Io(e) } }

fn visit(path: &Path, limits: Limits, mut f: impl FnMut(u64, &[u8], Row) -> Result<(), TrimError>) -> Result<(), TrimError> {
    let mut reader = BufReader::with_capacity(256 * 1024, File::open(path)?);
    let mut line = Vec::new();
    let mut number = 0;
    loop {
        line.clear();
        if reader.by_ref().take(limits.line + 1).read_until(b'\n', &mut line)? == 0 { break; }
        number += 1;
        if number > limits.rows { return Err(TrimError::Malformed("row limit exceeded".into())); }
        if line.len() as u64 > limits.line { return Err(TrimError::Malformed(format!("record too large at line {number}"))); }
        if line.last() != Some(&b'\n') {
            return Err(TrimError::Malformed(format!("incomplete record at line {number}")));
        }
        let row = serde_json::from_slice(&line).map_err(|e| TrimError::Malformed(format!("line {number}: {e}")))?;
        f(number, &line, row)?;
    }
    Ok(())
}

/// The returned file has a fresh UUID in the current Claude project dir.
/// Every input record is preserved byte-for-byte, in original order. The
/// closure includes all available references, including older logical links;
/// `allUuids` can name records already absent in the original transcript.
pub(crate) fn create(source: &Path, project_dir: &Path) -> Result<PathBuf, TrimError> {
    create_with_limits(source, project_dir, LIMITS)
}

fn create_with_limits(source: &Path, project_dir: &Path, limits: Limits) -> Result<PathBuf, TrimError> {
    let original = std::fs::metadata(source)?;
    let mut index: HashMap<String, Vec<Links>> = HashMap::new();
    let mut rows: Vec<(u64, Option<String>, Links)> = Vec::new();
    let mut index_bytes = 0usize;
    let (mut first_uuid, mut boundary_line, mut boundary) = (None, None, None);
    visit(source, limits, |n, _, row| {
        if row.kind.as_deref() == Some("file-history-snapshot") && row.message_id.is_none() {
            return Err(TrimError::Malformed(format!("file-history snapshot at line {n} has no messageId")));
        }
        // Account for both copies of indexed links, map/vector allocation and
        // strings. The deliberately generous overhead bounds allocator use.
        let string_bytes = row.uuid.as_ref().map_or(0, String::len)
            + row.parent_uuid.as_ref().map_or(0, String::len)
            + row.logical_parent_uuid.as_ref().map_or(0, String::len);
        index_bytes = index_bytes.saturating_add(512).saturating_add(string_bytes.saturating_mul(4));
        if index_bytes > limits.index { return Err(TrimError::Malformed("index memory limit exceeded".into())); }
        rows.push((n, row.uuid.clone(), Links { parent: row.parent_uuid.clone(), logical: row.logical_parent_uuid.clone() }));
        if let Some(id) = row.uuid.as_ref() {
            first_uuid.get_or_insert(n);
            index.entry(id.clone()).or_default().push(Links { parent: row.parent_uuid.clone(), logical: row.logical_parent_uuid.clone() });
        }
        if row.subtype.as_deref() == Some("compact_boundary") {
            boundary_line = Some(n);
            boundary = Some(row);
        }
        Ok(())
    })?;
    let boundary_line = boundary_line.ok_or(TrimError::NoBoundary)?;
    let boundary = boundary.ok_or(TrimError::NoBoundary)?;
    let first_uuid = first_uuid.ok_or_else(|| TrimError::Malformed("no UUID records".into()))?;
    if boundary.uuid.is_none() { return Err(TrimError::Malformed("boundary has no UUID".into())); }
    let preserved = boundary.compact_metadata.and_then(|m| m.preserved_messages).unwrap_or_default();
    let mut required: HashSet<String> = preserved.uuids.into_iter().collect();
    required.extend(preserved.anchor_uuid);
    required.extend(boundary.logical_parent_uuid);
    for id in &required {
        if !index.contains_key(id) { return Err(TrimError::Malformed(format!("missing referenced UUID {id}"))); }
    }
    // Some Claude versions record IDs of already-dropped messages in
    // allUuids. Their absence is preserved rather than invented.
    required.extend(preserved.all_uuids.into_iter().filter(|id| index.contains_key(id)));
    // Every tail record is copied; preserve each of its pre-tail references
    // too, so the leaf's chain cannot change even for an unusual branch.
    let tail_ids: HashSet<&str> = rows.iter().filter(|(n, _, _)| *n >= boundary_line)
        .filter_map(|(_, id, _)| id.as_deref()).collect();
    for (_, _, links) in rows.iter().filter(|(n, _, _)| *n >= boundary_line) {
        for id in [links.parent.as_ref(), links.logical.as_ref()].into_iter().flatten() {
            if index.contains_key(id) { required.insert(id.clone()); }
        }
    }
    let mut pending: Vec<String> = required.iter().cloned().collect();
    while let Some(id) = pending.pop() {
        let Some(links) = index.get(&id) else { continue };
        for link in links {
            for next in [link.parent.as_ref(), link.logical.as_ref()].into_iter().flatten() {
                if index.contains_key(next) && required.insert(next.clone()) { pending.push(next.clone()); }
            }
        }
    }
    let target = project_dir.join(format!("{}.jsonl", uuid::Uuid::new_v4()));
    let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&target)?;
    let result = (|| -> Result<(), TrimError> {
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        let mut seen = HashSet::new();
        visit(source, limits, |n, raw, row| {
            let selected = row.uuid.as_ref().is_some_and(|id| required.contains(id));
            let dependent = row.message_id.as_deref().is_some_and(|id| required.contains(id) || tail_ids.contains(id));
            if n < first_uuid || n >= boundary_line || selected || dependent {
                if let Some(id) = row.uuid { if required.contains(&id) { seen.insert(id); } }
                writer.write_all(raw)?;
            }
            Ok(())
        })?;
        let after = std::fs::metadata(source)?;
        if seen != required || original.len() != after.len() || original.modified()? != after.modified()? {
            return Err(TrimError::Malformed("source changed during trim".into()));
        }
        writer.flush()?;
        Ok(())
    })();
    if let Err(e) = result { let _ = std::fs::remove_file(&target); return Err(e); }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_transitive_parents_and_logical_links_and_the_exact_tail() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.jsonl");
        let input = concat!(
            "{\"type\":\"custom-title\",\"customTitle\":\"lineage\"}\n",
            "{\"uuid\":\"root\",\"parentUuid\":null,\"type\":\"user\"}\n",
            "{\"uuid\":\"irrelevant\",\"type\":\"user\"}\n",
            "{\"uuid\":\"older-boundary\",\"parentUuid\":null,\"logicalParentUuid\":\"root\"}\n",
            "{\"uuid\":\"preserved\",\"parentUuid\":\"older-boundary\"}\n",
            "{\"uuid\":\"boundary\",\"parentUuid\":null,\"logicalParentUuid\":\"preserved\",\"subtype\":\"compact_boundary\",\"compactMetadata\":{\"preservedMessages\":{\"uuids\":[\"preserved\"],\"allUuids\":[\"preserved\",\"already-dropped\"]}}}\n",
            "{\"uuid\":\"leaf\",\"parentUuid\":\"boundary\",\"type\":\"assistant\"}\n"
        );
        std::fs::write(&source, input).unwrap();
        let target = create(&source, dir.path()).unwrap();
        let out = std::fs::read_to_string(&target).unwrap();
        assert_eq!(std::fs::read_to_string(&source).unwrap(), input);
        assert!(!out.contains("irrelevant"));
        for id in ["root", "older-boundary", "preserved", "boundary", "leaf"] { assert!(out.contains(id), "{id}"); }
        assert!(out.starts_with("{\"type\":\"custom-title\""));
        assert!(out.ends_with("{\"uuid\":\"leaf\",\"parentUuid\":\"boundary\",\"type\":\"assistant\"}\n"));
    }

    #[test]
    fn refuses_missing_preserved_record_and_incomplete_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.jsonl");
        std::fs::write(&source, "{\"uuid\":\"b\",\"subtype\":\"compact_boundary\",\"compactMetadata\":{\"preservedMessages\":{\"uuids\":[\"missing\"]}}}\n").unwrap();
        assert!(matches!(create(&source, dir.path()), Err(TrimError::Malformed(_))));
        std::fs::write(&source, "{\"uuid\":\"b\"").unwrap();
        assert!(matches!(create(&source, dir.path()), Err(TrimError::Malformed(_))));
        std::fs::write(&source, "{\"uuid\":\"u\"}\n").unwrap();
        assert!(matches!(create(&source, dir.path()), Err(TrimError::NoBoundary)));
        std::fs::write(&source, "{\"uuid\":\"u\"}\n{\"type\":\"file-history-snapshot\"}\n{\"uuid\":\"b\",\"subtype\":\"compact_boundary\"}\n").unwrap();
        assert!(matches!(create(&source, dir.path()), Err(TrimError::Malformed(_))));
    }

    #[test]
    fn keeps_snapshots_for_selected_and_tail_messages() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.jsonl");
        std::fs::write(&source, concat!(
            "{\"uuid\":\"root\",\"type\":\"user\"}\n",
            "{\"type\":\"file-history-snapshot\",\"messageId\":\"root\",\"snapshot\":\"keep-root\"}\n",
            "{\"type\":\"file-history-snapshot\",\"messageId\":\"tail\",\"snapshot\":\"keep-tail\"}\n",
            "{\"type\":\"file-history-snapshot\",\"messageId\":\"other\",\"snapshot\":\"drop-other\"}\n",
            "{\"uuid\":\"boundary\",\"subtype\":\"compact_boundary\",\"logicalParentUuid\":\"root\"}\n",
            "{\"uuid\":\"tail\",\"parentUuid\":\"boundary\"}\n"
        )).unwrap();
        let out = std::fs::read_to_string(create(&source, dir.path()).unwrap()).unwrap();
        assert!(out.contains("keep-root"));
        assert!(out.contains("keep-tail"));
        assert!(!out.contains("drop-other"));
    }

    #[test]
    fn refuses_inputs_exceeding_any_scan_limit_without_creating_a_trim() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.jsonl");
        std::fs::write(&source, "{\"uuid\":\"root\"}\n{\"uuid\":\"b\",\"subtype\":\"compact_boundary\"}\n").unwrap();
        for limits in [
            Limits { line: 8, ..LIMITS },
            Limits { rows: 1, ..LIMITS },
            Limits { index: 1, ..LIMITS },
        ] {
            assert!(matches!(create_with_limits(&source, dir.path(), limits), Err(TrimError::Malformed(_))));
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }
}
