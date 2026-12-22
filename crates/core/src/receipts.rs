//! Receipt photos in `data/receipts/`: storing and reading them, and receipts as the pages
//! show them, including correcting the text a receipt was read from.

use crate::db;
use crate::store::{self, file_name, list_files, open_db, Dirs};
use anyhow::{anyhow, bail, Context, Result};
use receipt::{Receipt, ShopFormat};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

pub use receipt::Ocr;

pub(crate) const PHOTO_EXTENSIONS: [&str; 3] = ["jpg", "jpeg", "png"];

pub enum ReceiptState {
    /// Stored, but not read yet.
    Pending,
    Read(db::ReceiptSummary),
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    /// Stored, but not read yet.
    Pending,
    Ok,
    /// The items don't add up to the total.
    Unbalanced,
    /// No shop format could read the text.
    Unparsed,
}

impl Status {
    pub(crate) fn of(parsed: &Result<Receipt>) -> Status {
        match parsed {
            Ok(r) if r.is_balanced() => Status::Ok,
            Ok(_) => Status::Unbalanced,
            Err(_) => Status::Unparsed,
        }
    }

    /// The name in the database.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Ok => "ok",
            Status::Unbalanced => "unbalanced",
            Status::Unparsed => "unparsed",
        }
    }
}

/// Held while a receipt is read or its text corrected, so a slow reading can't overwrite a
/// correction made meanwhile.
static READING: Mutex<()> = Mutex::new(());

fn reading() -> MutexGuard<'static, ()> {
    // The guarded state is in files and the database, so a panic elsewhere leaves nothing broken.
    READING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Loads the OCR model, e.g. to fail at server start rather than on the first photo.
pub fn load_ocr(dirs: &Dirs) -> Result<Ocr> {
    Ocr::load(&dirs.models)
}

pub struct StoredReceipt {
    /// File name in receipts/.
    pub photo: String,
    /// "manual" if the text comes from a hand-corrected .txt file, else "ocr".
    pub text_source: &'static str,
    pub text: String,
    pub parsed: Result<Receipt>,
}

/// Stores a photo under its content hash and returns its path. Storing the same photo twice
/// does no harm.
pub fn store_photo(dirs: &Dirs, bytes: &[u8], extension: &str) -> Result<PathBuf> {
    let extension = extension.to_lowercase();
    if !PHOTO_EXTENSIONS.contains(&extension.as_str()) {
        bail!("Unsupported photo type '{extension}'");
    }
    let hash: String = Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let receipts = dirs.data.join("receipts");
    std::fs::create_dir_all(&receipts)?;
    let path = receipts.join(format!("{hash}.{extension}"));
    if !path.exists() {
        // Write under another name first, so the server never reads a half-written photo.
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(path)
}

/// Reads a stored photo and puts it into the database, replacing an earlier reading.
pub fn process_photo(dirs: &Dirs, ocr: &mut Option<Ocr>, path: &Path) -> Result<StoredReceipt> {
    let _reading = reading();
    process(dirs, ocr, path)
}

fn process(dirs: &Dirs, ocr: &mut Option<Ocr>, path: &Path) -> Result<StoredReceipt> {
    let formats = receipt::load_formats(&dirs.formats.join("receipts"))?;
    let stored = read_photo(path, &formats, &dirs.models, ocr, false)?;
    let mut conn = open_db(dirs)?;
    let tx = conn.transaction()?;
    db::put_receipt(&tx, &stored)?;
    // The new receipt may explain a bank line or a cash withdrawal.
    store::link_all(&tx, dirs, &formats)?;
    tx.commit()?;
    Ok(stored)
}

/// Reads a stored photo unless it is in the database already, e.g. because it was sent twice.
pub fn process_if_new(
    dirs: &Dirs,
    ocr: &mut Option<Ocr>,
    path: &Path,
) -> Result<Option<StoredReceipt>> {
    let _reading = reading();
    if db::receipt_summary(&open_db(dirs)?, &file_name(path))?.is_some() {
        return Ok(None);
    }
    process(dirs, ocr, path).map(Some)
}

/// The ID the app knows a photo by: its content hash.
pub fn photo_id(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

pub fn receipt_state(dirs: &Dirs, path: &Path) -> Result<ReceiptState> {
    Ok(
        match db::receipt_summary(&open_db(dirs)?, &file_name(path))? {
            Some(summary) => ReceiptState::Read(summary),
            None => ReceiptState::Pending,
        },
    )
}

/// Finds a stored photo by its content hash.
pub fn find_photo(dirs: &Dirs, hash: &str) -> Option<PathBuf> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    PHOTO_EXTENSIONS
        .iter()
        .map(|ext| dirs.data.join("receipts").join(format!("{hash}.{ext}")))
        .find(|path| path.exists())
}

/// Photos that are stored but not yet in the database, e.g. because the server stopped
/// before it read them.
pub fn unprocessed_photos(dirs: &Dirs) -> Result<Vec<PathBuf>> {
    unprocessed(&open_db(dirs)?, dirs)
}

fn unprocessed(conn: &Connection, dirs: &Dirs) -> Result<Vec<PathBuf>> {
    let mut unprocessed = Vec::new();
    for path in list_files(&dirs.data.join("receipts"), &PHOTO_EXTENSIONS)? {
        if db::receipt_summary(conn, &file_name(&path))?.is_none() {
            unprocessed.push(path);
        }
    }
    Ok(unprocessed)
}

pub(crate) fn read_photo(
    path: &Path,
    formats: &[ShopFormat],
    models: &Path,
    ocr: &mut Option<Ocr>,
    reread: bool,
) -> Result<StoredReceipt> {
    let photo = file_name(path);
    let manual = path.with_extension("txt");
    let cache = path.with_extension("ocr.txt");
    if manual.exists() {
        let text = std::fs::read_to_string(&manual)?;
        let parsed = receipt::parse(&text, formats);
        return Ok(StoredReceipt {
            photo,
            text_source: "manual",
            text,
            parsed,
        });
    }
    if cache.exists() && !reread {
        let text = std::fs::read_to_string(&cache)?;
        let parsed = receipt::parse(&text, formats);
        return Ok(StoredReceipt {
            photo,
            text_source: "ocr",
            text,
            parsed,
        });
    }
    let ocr = match ocr {
        Some(ocr) => ocr,
        None => ocr.insert(Ocr::load(models)?),
    };
    let read = receipt::load_photo(path).and_then(|img| receipt::read_receipt(ocr, &img, formats));
    // A broken photo must not stop a rebuild; it shows up as unparsed with the error.
    let (text, parsed) = match read {
        Ok(read) => read,
        Err(e) => (String::new(), Err(e)),
    };
    // Without a matching format the up/down choice may be wrong, so read again next time.
    if parsed.is_ok() {
        std::fs::write(&cache, &text)?;
    }
    Ok(StoredReceipt {
        photo,
        text_source: "ocr",
        text,
        parsed,
    })
}

pub struct Entry {
    /// The photo's content hash, which also identifies it in the app.
    pub id: String,
    pub status: Status,
    pub shop: Option<String>,
    pub date: Option<String>,
    pub time: Option<String>,
    pub total_cents: Option<i64>,
    pub items_cents: Option<i64>,
    pub payment: Option<String>,
    /// Another photo of the same purchase counts instead of this one.
    pub retaken: bool,
    /// Description of the bank line the receipt explains, if any.
    pub bank_line: Option<String>,
    /// Date (YYYY-MM-DD) and account of that bank line.
    pub bank_date: Option<String>,
    pub bank_account: Option<String>,
}

pub struct Detail {
    pub entry: Entry,
    pub items: Vec<Item>,
    /// The text the receipt was parsed from.
    pub text: String,
    /// The text was corrected by hand.
    pub corrected: bool,
    pub error: Option<String>,
}

pub struct Item {
    pub name: String,
    pub cents: i64,
}

const ENTRY_COLUMNS: &str = "r.photo, r.status, r.shop, r.date, r.time, r.total_cents,
    r.items_cents, r.payment, r.retaken,
    (select s.date || ' ' || s.account || ': ' || s.party2 || ' ' || printf('%.2f', s.cents / 100.0)
     from link l join statement s on s.id = l.statement_id where l.receipt_id = r.id),
    (select s.date from link l join statement s on s.id = l.statement_id where l.receipt_id = r.id),
    (select s.account from link l join statement s on s.id = l.statement_id where l.receipt_id = r.id)";

fn entry(row: &rusqlite::Row) -> rusqlite::Result<Entry> {
    let photo: String = row.get(0)?;
    Ok(Entry {
        id: photo.split('.').next().unwrap_or_default().to_string(),
        status: match row.get_ref(1)?.as_str()? {
            "ok" => Status::Ok,
            "unbalanced" => Status::Unbalanced,
            "unparsed" => Status::Unparsed,
            other => {
                return Err(rusqlite::Error::InvalidColumnType(
                    1,
                    other.into(),
                    rusqlite::types::Type::Text,
                ))
            }
        },
        shop: row.get(2)?,
        date: row.get(3)?,
        time: row.get(4)?,
        total_cents: row.get(5)?,
        items_cents: row.get(6)?,
        payment: row.get(7)?,
        retaken: row.get(8)?,
        bank_line: row.get(9)?,
        bank_date: row.get(10)?,
        bank_account: row.get(11)?,
    })
}

fn pending(id: String) -> Entry {
    Entry {
        id,
        status: Status::Pending,
        shop: None,
        date: None,
        time: None,
        total_cents: None,
        items_cents: None,
        payment: None,
        retaken: false,
        bank_line: None,
        bank_date: None,
        bank_account: None,
    }
}

/// Photos not read yet first, then the newest purchases.
pub fn list(dirs: &Dirs) -> Result<Vec<Entry>> {
    store::read(dirs, |conn| list_in(conn, dirs))
}

fn list_in(conn: &Connection, dirs: &Dirs) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = unprocessed(conn, dirs)?
        .iter()
        .map(|p| pending(photo_id(p)))
        .collect();
    let mut stmt = conn.prepare(&format!(
        "select {ENTRY_COLUMNS} from receipt r order by r.date desc, r.time desc"
    ))?;
    for row in stmt.query_map([], entry)? {
        entries.push(row?);
    }
    Ok(entries)
}

pub fn detail(dirs: &Dirs, id: &str) -> Result<Option<Detail>> {
    let Some(path) = find_photo(dirs, id) else {
        return Ok(None);
    };
    store::read(dirs, |conn| detail_in(conn, id, &path))
}

fn detail_in(conn: &Connection, id: &str, path: &Path) -> Result<Option<Detail>> {
    let found = conn
        .query_row(
            &format!(
                "select {ENTRY_COLUMNS}, r.id as receipt_id, r.text as text,
                     r.text_source as text_source, r.error as error
                 from receipt r where r.photo = ?1"
            ),
            [file_name(path)],
            // By name, as ENTRY_COLUMNS decides the positions.
            |row| {
                Ok((
                    entry(row)?,
                    row.get::<_, i64>("receipt_id")?,
                    row.get::<_, String>("text")?,
                    row.get::<_, String>("text_source")?,
                    row.get::<_, Option<String>>("error")?,
                ))
            },
        )
        .optional()?;
    let Some((entry, receipt_id, text, text_source, error)) = found else {
        return Ok(Some(Detail {
            entry: pending(id.to_string()),
            items: Vec::new(),
            text: String::new(),
            corrected: false,
            error: None,
        }));
    };
    let mut stmt =
        conn.prepare("select name, cents from item where receipt_id = ?1 order by position")?;
    let items = stmt
        .query_map(params![receipt_id], |row| {
            Ok(Item {
                name: row.get(0)?,
                cents: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(Detail {
        entry,
        items,
        text,
        corrected: text_source == "manual",
        error,
    }))
}

/// The photo's bytes and media type.
pub fn photo(dirs: &Dirs, id: &str) -> Result<Option<(Vec<u8>, &'static str)>> {
    let Some(path) = find_photo(dirs, id) else {
        return Ok(None);
    };
    let media_type = match path.extension().and_then(|e| e.to_str()) {
        Some("png") => "image/png",
        _ => "image/jpeg",
    };
    Ok(Some((std::fs::read(&path)?, media_type)))
}

/// Replaces the text the receipt is read from, e.g. to fix a misread price. The text is kept
/// next to the photo and wins over OCR from now on, also in a rebuild.
pub fn correct_text(dirs: &Dirs, id: &str, text: &str) -> Result<()> {
    let path = find_photo(dirs, id).ok_or_else(|| anyhow!("Unknown receipt"))?;
    if text.trim().is_empty() {
        bail!("The text is empty");
    }
    // Browsers send line breaks as CRLF.
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let _reading = reading();
    std::fs::write(path.with_extension("txt"), text)?;
    process(dirs, &mut None, &path)
        .context("Saved the text, but reading the receipt again failed")?;
    Ok(())
}

/// Drops the hand-corrected and the cached OCR text and the receipt's reading, so the photo is
/// read from scratch, e.g. after an OCR fix. Returns the photo's path for the reading queue.
pub fn forget_reading(dirs: &Dirs, id: &str) -> Result<PathBuf> {
    let path = find_photo(dirs, id).ok_or_else(|| anyhow!("Unknown receipt"))?;
    let _reading = reading();
    for extension in ["txt", "ocr.txt"] {
        match std::fs::remove_file(path.with_extension(extension)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    open_db(dirs)?.execute("delete from receipt where photo = ?1", [file_name(&path)])?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::statements::{add_statement, create_account};

    /// Receipts from the app arrive after the bank lines and must still get linked.
    #[test]
    fn links_a_receipt_that_arrives_later() {
        let data = tempfile::tempdir().unwrap();
        let dirs = Dirs {
            data: data.path().to_path_buf(),
            formats: PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../formats")),
            models: PathBuf::from("unused"),
        };
        create_account(&dirs, "giro", "dkb_new").unwrap();
        let export = "\"Girokonto\";\"DE00\"\n\"\"\n\"\"\n\"\"\n\
            \"Buchungsdatum\";\"Wertstellung\";\"Status\";\"Zahlungspflichtige*r\";\"Zahlungsempfänger*in\";\"Verwendungszweck\";\"Umsatztyp\";\"IBAN\";\"Betrag (€)\"\n\
            \"24.11.26\";\"24.11.26\";\"Gebucht\";\"Me\";\"ALDI SUED\";\"Einkauf\";\"Ausgang\";\"DE1\";\"-2,08\"\n";
        add_statement(&dirs, "giro", export.as_bytes()).unwrap();

        let photo = store_photo(&dirs, b"not read", "jpg").unwrap();
        // A hand-corrected text means the photo itself is never read.
        std::fs::write(
            photo.with_extension("txt"),
            "ALDI SUD\n191682 Pommes Frites 1kg 1,59 A\n202730 River Zero 0,49 B\nBezahlung DKB Visa Debit\nBetrag 2,08 EUR\n23.11.2026 12:50 T-ID 1\n",
        )
        .unwrap();
        process_photo(&dirs, &mut None, &photo).unwrap();
        let links: i64 = open_db(&dirs)
            .unwrap()
            .query_row("select count(*) from link", [], |r| r.get(0))
            .unwrap();
        assert_eq!(links, 1);
    }
}
