//! Local launcher storage metadata. Only Codex's small title index is read, never rollouts.
use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Serialize)]
pub struct LauncherInventory {
    pub command_prefix: String,
    pub directories: Vec<LauncherStorage>,
    pub more_profiles: bool,
}

#[derive(Serialize)]
pub struct LauncherStorage {
    pub launcher: &'static str,
    pub path: PathBuf,
    pub present: bool,
    pub profile_id: Option<String>,
    /// None when local title inspection is unavailable, empty for an empty or missing index.
    pub recent: Option<Vec<CodexThread>>,
}

#[derive(Deserialize, Serialize)]
pub struct CodexThread {
    pub id: String,
    pub thread_name: String,
}

pub const DEFAULT_CODEX_PROFILE: &str = "codex-app-default";
const MAX_SAVED_PROFILES: usize = 128;

impl LauncherInventory {
    /// Discover v0.3.17 and earlier homes in place so absolute rollout paths remain valid.
    pub fn include_saved_profiles(&mut self, sessions: &Path) -> io::Result<()> {
        let entries = match fs::read_dir(sessions) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let mut saved = Vec::new();
        for entry in entries {
            let entry = entry?;
            let name = entry.file_name();
            let Some(raw) = name.to_str().and_then(|s| s.strip_prefix("codex-app-")) else {
                continue;
            };
            if !Uuid::parse_str(raw).is_ok_and(|id| id.simple().to_string() == raw)
                || !entry.file_type()?.is_dir()
            {
                continue;
            }
            let path = entry.path().join("codex-home");
            if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
                if saved.len() == MAX_SAVED_PROFILES {
                    self.more_profiles = true;
                    break;
                }
                saved.push(LauncherStorage {
                    launcher: "cxa",
                    path,
                    present: true,
                    profile_id: Some(raw.to_owned()),
                    recent: None,
                });
            }
        }
        saved.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
        self.directories.extend(saved);
        Ok(())
    }
}

/// Read just the newest 64 KiB. Older installations may have no title index at all.
pub fn recent_codex_threads(home: &Path) -> io::Result<Vec<CodexThread>> {
    const INDEX_BYTES: u64 = 64 * 1024;
    let path = home.join("session_index.jsonl");
    match fs::symlink_metadata(&path) {
        Ok(meta) if !meta.is_file() => return Ok(Vec::new()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
        Ok(_) => {}
    }
    let mut file = File::open(path)?;
    let start = file.metadata()?.len().saturating_sub(INDEX_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    file.take(INDEX_BYTES).read_to_end(&mut buf)?;
    let mut lines = buf.split(|b| *b == b'\n');
    if start != 0 {
        lines.next();
    }
    let mut result = Vec::new();
    for line in lines.rev() {
        let Ok(mut row) = serde_json::from_slice::<CodexThread>(line) else {
            continue;
        };
        if Uuid::parse_str(&row.id).is_err()
            || row.thread_name.trim().is_empty()
            || result.iter().any(|old: &CodexThread| old.id == row.id)
        {
            continue;
        }
        row.thread_name = row.thread_name.chars().take(160).collect();
        result.push(row);
        if result.len() == 12 {
            break;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn index_tail_tolerates_partial_records_and_prefers_the_newest_title() -> io::Result<()> {
        let home = std::env::temp_dir().join(format!("lg-title-index-{}", Uuid::new_v4()));
        fs::create_dir(&home)?;
        let id = Uuid::new_v4().to_string();
        let mut bytes = vec![b'x'; 70_000];
        for name in ["Old title", "Current title"] {
            bytes.push(b'\n');
            bytes.extend(serde_json::to_vec(
                &serde_json::json!({"id":id,"thread_name":name}),
            )?);
        }
        bytes.extend_from_slice(b"\n{");
        fs::write(home.join("session_index.jsonl"), bytes)?;
        let rows = recent_codex_threads(&home)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows.first().map(|row| row.thread_name.as_str()),
            Some("Current title")
        );
        fs::remove_dir_all(home)
    }
}
