//! Construct a separate Claude resume source without changing its lineage.
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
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

/// A structural refusal is safe to fall back from; an I/O failure is not
/// silently treated as proof of an equivalent trim.
#[derive(Debug)]
pub(crate) enum TrimError { NoBoundary, Malformed(String), Io(io::Error) }
impl From<io::Error> for TrimError { fn from(e: io::Error) -> Self { Self::Io(e) } }

fn visit(path: &Path, mut f: impl FnMut(u64, &[u8], Row) -> Result<(), TrimError>) -> Result<(), TrimError> {
    let mut reader = BufReader::with_capacity(256 * 1024, File::open(path)?);
    let mut line = Vec::new();
    let mut number = 0;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 { break; }
        number += 1;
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
    let original = std::fs::metadata(source)?;
    let mut index: HashMap<String, Vec<Links>> = HashMap::new();
    let mut rows: Vec<(u64, Links)> = Vec::new();
    let (mut first_uuid, mut boundary_line, mut boundary) = (None, None, None);
    visit(source, |n, _, row| {
        rows.push((n, Links { parent: row.parent_uuid.clone(), logical: row.logical_parent_uuid.clone() }));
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
    for (_, links) in rows.iter().filter(|(n, _)| *n >= boundary_line) {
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
        visit(source, |n, raw, row| {
            let selected = row.uuid.as_ref().is_some_and(|id| required.contains(id));
            if n < first_uuid || n >= boundary_line || selected {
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
    }
}
