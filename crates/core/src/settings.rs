//! The two settings files in the data folder, edited as text: `groups.toml` and `links.toml`.

use crate::link::Overrides;
use crate::report::{self, GroupConfig};
use crate::store::{self, Dirs};
use anyhow::{Context, Result};

#[derive(Clone, Copy)]
pub enum File {
    /// Which group bank lines and receipt items count in.
    Groups,
    /// Which bank lines are cash withdrawals, and corrections of receipt links.
    Links,
}

impl File {
    fn name(self) -> &'static str {
        match self {
            File::Groups => "groups.toml",
            File::Links => "links.toml",
        }
    }
}

/// The file's text; empty if it doesn't exist yet.
pub fn read(dirs: &Dirs, file: File) -> Result<String> {
    let path = dirs.data.join(file.name());
    if !path.exists() {
        return Ok(String::new());
    }
    Ok(std::fs::read_to_string(path)?)
}

/// Saves the text if it is valid; a broken file would stop every report.
pub fn save(dirs: &Dirs, file: File, text: &str) -> Result<()> {
    // Browsers send line breaks as CRLF.
    let text = text.replace("\r\n", "\n");
    match file {
        File::Groups => {
            let config: GroupConfig = toml::from_str(&text).context(file.name())?;
            report::check_groups(&config).context(file.name())?;
        }
        File::Links => {
            let overrides: Overrides = toml::from_str(&text).context(file.name())?;
            overrides.check().context(file.name())?;
        }
    }
    std::fs::create_dir_all(&dirs.data)?;
    let path = dirs.data.join(file.name());
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, &path)?;
    if let File::Links = file {
        store::reload_statements(dirs).context(
            "Saved links.toml, but the overview isn't updated until the next export upload or deletion",
        )?;
    }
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
        save(&dirs, File::Groups, "[parties]\r\n\"rewe\" = \"Food\"\r\n").unwrap();
        for broken in [
            "[parties]\n\"rewe(\" = \"Food\"",
            "[partys]\n\"rewe\" = \"Food\"",
            "[parties",
        ] {
            assert!(save(&dirs, File::Groups, broken).is_err(), "{broken}");
        }
        assert_eq!(
            read(&dirs, File::Groups).unwrap(),
            "[parties]\n\"rewe\" = \"Food\"\n"
        );
        assert!(save(&dirs, File::Links, "cash_withdrawal = \"(\"").is_err());
        save(&dirs, File::Links, "cash_withdrawal = \"sparkasse\"").unwrap();
    }
}
