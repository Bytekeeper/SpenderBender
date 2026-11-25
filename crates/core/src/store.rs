//! The data folder holds the sources; the database is derived from it.
//!
//! ```text
//! data/
//!   spenben.sqlite                 the database (cache)
//!   receipts/<sha256>.jpg          photo (source)
//!   receipts/<sha256>.txt          hand-corrected text (source, wins over OCR)
//!   receipts/<sha256>.ocr.txt      OCR text (cache)
//!   statements/<account>/account.toml   format = "dkb_new"
//!   statements/<account>/*.csv     bank exports (source)
//!   links.toml                     corrections for linking receipts to bank lines (source)
//! ```

use crate::receipts::{self, PHOTO_EXTENSIONS};
use crate::statements;
use crate::{db, link};
use anyhow::{Context, Result};
use receipt::ShopFormat;
use rusqlite::Connection;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const DB_FILE: &str = "spenben.sqlite";

#[derive(Clone)]
pub struct Dirs {
    /// Data folder with receipts/, statements/ and the database.
    pub data: PathBuf,
    /// Folder with the bank formats and receipts/ shop formats.
    pub formats: PathBuf,
    /// Folder with the OCR model files.
    pub models: PathBuf,
}

pub struct Rebuilt {
    /// Number of receipts per status: ok, unbalanced, unparsed.
    pub receipts: BTreeMap<String, usize>,
    pub statement_lines: usize,
    pub links: link::LinkSummary,
}

/// Recreates the database from the data folder.
pub fn rebuild(dirs: &Dirs, reread: bool) -> Result<Rebuilt> {
    std::fs::create_dir_all(&dirs.data)?;
    let tmp = dirs.data.join(format!("{DB_FILE}.tmp"));
    if tmp.exists() {
        std::fs::remove_file(&tmp)?;
    }
    let mut conn = db::open(&tmp)?.context("New database has an old version")?;
    let tx = conn.transaction()?;

    let formats = receipt::load_formats(&dirs.formats.join("receipts"))?;
    let mut ocr = None;
    let mut status_counts = BTreeMap::new();
    for photo in list_files(&dirs.data.join("receipts"), &PHOTO_EXTENSIONS)? {
        let stored = receipts::read_photo(&photo, &formats, &dirs.models, &mut ocr, reread)?;
        let status = match &stored.parsed {
            Ok(r) if r.is_balanced() => "ok",
            Ok(_) => "unbalanced",
            Err(_) => "unparsed",
        };
        *status_counts.entry(status.to_string()).or_default() += 1;
        db::put_receipt(&tx, &stored)?;
    }

    let statement_count = statements::import_statements(&tx, dirs)?;
    let links = link_all(&tx, dirs, &formats)?;

    tx.commit()?;
    drop(conn);
    std::fs::rename(&tmp, dirs.data.join(DB_FILE))?;
    Ok(Rebuilt {
        receipts: status_counts,
        statement_lines: statement_count,
        links,
    })
}

/// Links receipts to bank lines from scratch; with `links.toml` corrections if there are any.
pub(crate) fn link_all(
    conn: &Connection,
    dirs: &Dirs,
    formats: &[ShopFormat],
) -> Result<link::LinkSummary> {
    let overrides_file = dirs.data.join("links.toml");
    let overrides = if overrides_file.exists() {
        read_toml(&overrides_file)?
    } else {
        Default::default()
    };
    conn.execute_batch("delete from link; delete from cash_use; update statement set cash = 0;")?;
    link::link_all(conn, formats, &overrides)
}

/// Reads the bank statements again and links the receipts anew. Unlike `rebuild`, it keeps
/// the receipts, whose photos may take seconds each to read.
pub fn reload_statements(dirs: &Dirs) -> Result<link::LinkSummary> {
    let formats = receipt::load_formats(&dirs.formats.join("receipts"))?;
    let mut conn = open_db(dirs)?;
    let tx = conn.transaction()?;
    // Deleting the lines also deletes their links.
    tx.execute("delete from statement", [])?;
    statements::import_statements(&tx, dirs)?;
    let links = link_all(&tx, dirs, &formats)?;
    tx.commit()?;
    Ok(links)
}

/// Opens the database, rebuilding it first if it is from an older version of the program.
pub fn open_db(dirs: &Dirs) -> Result<rusqlite::Connection> {
    std::fs::create_dir_all(&dirs.data)?;
    let path = dirs.data.join(DB_FILE);
    if let Some(conn) = db::open(&path)? {
        return Ok(conn);
    }
    rebuild(dirs, false)?;
    db::open(&path)?.context("The rebuilt database has an unexpected version")
}

pub(crate) fn list_files(dir: &Path, extensions: &[&str]) -> Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_lowercase);
        if path.is_file() && ext.is_some_and(|e| extensions.contains(&e.as_str())) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

pub(crate) fn list_dirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

pub(crate) fn read_toml<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("Parsing {}", path.display()))
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebuilds_from_data_folder() {
        let data = tempfile::tempdir().unwrap();
        let receipts = data.path().join("receipts");
        std::fs::create_dir_all(&receipts).unwrap();
        // A hand-corrected text means the photo itself is never read.
        std::fs::write(receipts.join("abc.jpg"), b"not read").unwrap();
        std::fs::write(
            receipts.join("abc.txt"),
            "ALDI SUD\n191682 Pommes Frites 1kg 1,59 A\n202730 River Zero 0,49 B\nBezahlung DKB Visa Debit\nBetrag 2,08 EUR\n23.11.2026 12:50 T-ID 1\n",
        )
        .unwrap();
        std::fs::write(
            receipts.join("def.txt"),
            "ALDI SUD\n191430 Laugenbrezeln 3,00 A\nSumme 3,00\nBar 5,00\nRückgeld 2,00\n22.11.2026 10:00\n",
        )
        .unwrap();
        std::fs::write(receipts.join("def.jpg"), b"not read").unwrap();
        // A misread second photo of the same cash purchase must not count again.
        std::fs::write(
            receipts.join("ghi.txt"),
            "ALDI SUD\n191430 Laugenbrezeln 8,00 A\nSumme 3,00\nBar 5,00\nRückgeld 2,00\n22.11.2026 10:00\n",
        )
        .unwrap();
        std::fs::write(receipts.join("ghi.jpg"), b"not read").unwrap();
        std::fs::write(
            data.path().join("links.toml"),
            "cash_withdrawal = 'SPARKASSE'\n",
        )
        .unwrap();
        let account = data.path().join("statements/giro");
        std::fs::create_dir_all(&account).unwrap();
        std::fs::write(account.join("account.toml"), "format = \"dkb_new\"\n").unwrap();
        let header = "\"Girokonto\";\"DE00\"\n\"Zeitraum:\";\"\"\n\"Kontostand\";\"\"\n\"\"\n\
            \"Buchungsdatum\";\"Wertstellung\";\"Status\";\"Zahlungspflichtige*r\";\"Zahlungsempfänger*in\";\"Verwendungszweck\";\"Umsatztyp\";\"IBAN\";\"Betrag (€)\"\n";
        let aldi = "\"24.11.26\";\"24.11.26\";\"Gebucht\";\"Me\";\"ALDI SUED\";\"Einkauf\";\"Ausgang\";\"DE1\";\"-2,08\"\n";
        let rent = "\"01.11.26\";\"01.11.26\";\"Gebucht\";\"Me\";\"Landlord\";\"Miete\";\"Ausgang\";\"DE2\";\"-800,00\"\n";
        std::fs::write(account.join("a.csv"), format!("{header}{rent}{aldi}")).unwrap();
        let atm = "\"21.11.26\";\"21.11.26\";\"Gebucht\";\"ISSUER\";\"SPARKASSE MUSTERSTADT\";\"VISA Debitkartenumsatz\";\"Ausgang\";\"DE3\";\"-50\"\n";
        std::fs::write(account.join("b.csv"), format!("{header}{aldi}{atm}")).unwrap();

        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats")),
            models: PathBuf::from("unused"),
        };
        let count = |conn: &rusqlite::Connection, sql: &str| -> i64 {
            conn.query_row(sql, [], |r| r.get(0)).unwrap()
        };
        for _ in 0..2 {
            rebuild(&dirs, false).unwrap();
            let conn = open_db(&dirs).unwrap();
            assert_eq!(
                count(
                    &conn,
                    "select count(*) from receipt where status = 'ok' and time = '12:50'"
                ),
                1
            );
            assert_eq!(count(&conn, "select count(*) from item"), 4);
            assert_eq!(
                count(&conn, "select count(*) from receipt where retaken = 1"),
                1
            );
            assert_eq!(count(&conn, "select count(*) from statement"), 3);
            assert_eq!(count(&conn, "select sum(cents) from statement"), -85208);
            // The Aldi card payment becomes its two items, the withdrawal becomes the cash
            // receipt's item and the rest; the total stays the same.
            assert_eq!(count(&conn, "select count(*) from link"), 1);
            assert_eq!(count(&conn, "select count(*) from cash_use"), 1);
            assert_eq!(count(&conn, "select count(*) from spending"), 5);
            assert_eq!(count(&conn, "select sum(cents) from spending"), -85208);
            assert_eq!(
                count(
                    &conn,
                    "select cents from spending where name = 'Cash without receipt'"
                ),
                -4700
            );
        }
    }

    /// A database from an older program version lacks columns; it is rebuilt from the files.
    #[test]
    fn rebuilds_an_old_database() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats")),
            models: PathBuf::from("unused"),
        };
        let old = rusqlite::Connection::open(data.path().join(DB_FILE)).unwrap();
        old.execute_batch("create table receipt (photo text); pragma user_version = 0;")
            .unwrap();
        drop(old);
        let conn = open_db(&dirs).unwrap();
        let texts: i64 = conn
            .query_row("select count(text) from receipt", [], |r| r.get(0))
            .unwrap();
        assert_eq!(texts, 0);
    }
}
