//! Invoices from Paperless, and the bank lines that paid them.

use crate::store::Dirs;
use anyhow::{Context, Result};
use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

/// A copy of what Paperless has; every fetch replaces it.
const DOCUMENTS: &str = "paperless.json";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    /// The document's number in Paperless.
    pub id: u64,
    pub title: String,
    pub date: NaiveDate,
    pub text: String,
}

pub fn documents(dirs: &Dirs) -> Result<Vec<Document>> {
    let path = dirs.data.join(DOCUMENTS);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let json = std::fs::read(&path)?;
    serde_json::from_slice(&json).with_context(|| format!("Parsing {}", path.display()))
}

pub fn store_documents(dirs: &Dirs, documents: &[Document]) -> Result<()> {
    std::fs::create_dir_all(&dirs.data)?;
    let path = dirs.data.join(DOCUMENTS);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(documents)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}
