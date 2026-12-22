//! The settings file in the data folder, edited as text: `links.toml` says which bank lines are
//! cash withdrawals, and corrects receipt links.

use crate::link::Overrides;
use crate::store::{self, Dirs};
use anyhow::{Context, Result};

const FILE: &str = "links.toml";

/// The file's text; empty if it doesn't exist yet.
pub fn read(dirs: &Dirs) -> Result<String> {
    let path = dirs.data.join(FILE);
    if !path.exists() {
        return Ok(String::new());
    }
    Ok(std::fs::read_to_string(path)?)
}

/// Saves the text if it is valid; a broken file would stop every report.
pub fn save(dirs: &Dirs, text: &str) -> Result<()> {
    // Browsers send line breaks as CRLF.
    let text = text.replace("\r\n", "\n");
    let overrides: Overrides = toml::from_str(&text).context(FILE)?;
    overrides.check().context(FILE)?;
    std::fs::create_dir_all(&dirs.data)?;
    let path = dirs.data.join(FILE);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    store::reload_statements(dirs).context(
        "Saved links.toml, but the overview isn't updated until the next export upload or deletion",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn keeps_the_file_when_the_text_is_invalid() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats")),
            models: PathBuf::from("unused"),
        };
        save(&dirs, "cash_withdrawal = \"sparkasse\"\r\n").unwrap();
        for broken in [
            "cash_withdrawal = \"(\"",
            "cash_withdrawl = \"sparkasse\"",
            "[[link",
        ] {
            assert!(save(&dirs, broken).is_err(), "{broken}");
        }
        assert_eq!(read(&dirs).unwrap(), "cash_withdrawal = \"sparkasse\"\n");
    }
}
