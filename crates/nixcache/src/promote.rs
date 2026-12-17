use std::path::PathBuf;

use tokio::fs;

use crate::{BuilderError, retention::invalid};
pub(crate) async fn collect_receipt_files(paths: &[PathBuf]) -> Result<Vec<PathBuf>, BuilderError> {
    let mut files = Vec::new();
    let mut dirs_to_visit = Vec::new();

    for p in paths {
        if p.is_dir() {
            dirs_to_visit.push(p.clone());
        } else if p.is_file() && p.extension().and_then(|ext| ext.to_str()) == Some("json") {
            files.push(p.clone());
        } else {
            return Err(invalid("missing or invalid receipt path"));
        }
    }

    while let Some(current_dir) = dirs_to_visit.pop() {
        let mut dir_entries = fs::read_dir(&current_dir).await?;
        while let Some(entry) = dir_entries.next_entry().await? {
            let file_path = entry.path();
            let file_type = entry.file_type().await?;
            if file_type.is_dir() {
                dirs_to_visit.push(file_path)
            } else if file_type.is_file() && file_path.extension().is_some_and(|ext| ext == "json")
            {
                files.push(file_path)
            }
        }
    }

    files.sort();
    files.dedup();
    Ok(files)
}
