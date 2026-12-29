//! The persisted view, `<MIMIC_TRUST_DIR>/state/mesh.json` (spec §7.9): written through a
//! temporary file and a rename, read back bounded and validated like a pulled view.

use std::path::Path;

use mimic_core::mesh::view::{Limits, View, etag_for};
use serde::Deserialize;

/// What the file holds besides the view.
const SLACK: usize = 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(rename = "fetchedAt")]
    fetched_at: u64,
    view: serde_json::Value,
}

/// `fetchedAt`, the view and its `ETag`; `None` without a file.
pub(super) fn read(path: &Path, limits: &Limits) -> Result<Option<(u64, View, String)>, String> {
    let cap = (limits.max_view_bytes + SLACK) as u64;
    let Some(text) = crate::files::read_regular(path, cap)? else {
        return Ok(None);
    };
    let file: File =
        serde_json::from_str(&text).map_err(|_| "not a mesh state file".to_string())?;
    let json = file.view.to_string();
    let view = View::from_json(&json, limits)?;
    // The canonical bytes of the view are what its `ETag` names.
    let etag = etag_for(view.format, &view.to_json());
    Ok(Some((file.fetched_at, view, etag)))
}

pub(super) fn write(path: &Path, fetched_at: u64, view_json: &str) -> Result<(), String> {
    let error = |what: &str, e: std::io::Error| format!("{what}: {}", e.kind());
    let dir = path.parent().ok_or("no directory")?;
    std::fs::create_dir_all(dir).map_err(|e| error("create directory", e))?;
    let text = format!("{{\"fetchedAt\":{fetched_at},\"view\":{view_json}}}");
    let temporary = dir.join("mesh.tmp");
    std::fs::write(&temporary, text).map_err(|e| error("write", e))?;
    std::fs::rename(&temporary, path).map_err(|e| error("rename", e))
}
