//! Receipts as the pages show them: a list, one receipt with its items and bank line, and
//! correcting the text a receipt was read from.

use crate::data::{self, Dirs};
use anyhow::{anyhow, bail, Result};
use rusqlite::{params, OptionalExtension};

pub struct Entry {
    /// The photo's content hash, which also identifies it in the app.
    pub id: String,
    /// "pending" while the photo is not read yet; else ok, unbalanced or unparsed.
    pub status: String,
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
     from link l join statement s on s.id = l.statement_id where l.receipt_id = r.id)";

fn entry(row: &rusqlite::Row) -> rusqlite::Result<Entry> {
    let photo: String = row.get(0)?;
    Ok(Entry {
        id: photo.split('.').next().unwrap_or_default().to_string(),
        status: row.get(1)?,
        shop: row.get(2)?,
        date: row.get(3)?,
        time: row.get(4)?,
        total_cents: row.get(5)?,
        items_cents: row.get(6)?,
        payment: row.get(7)?,
        retaken: row.get(8)?,
        bank_line: row.get(9)?,
    })
}

fn pending(id: String) -> Entry {
    Entry {
        id,
        status: "pending".into(),
        shop: None,
        date: None,
        time: None,
        total_cents: None,
        items_cents: None,
        payment: None,
        retaken: false,
        bank_line: None,
    }
}

/// Photos not read yet first, then the newest purchases.
pub fn list(dirs: &Dirs) -> Result<Vec<Entry>> {
    let mut entries: Vec<Entry> = data::unprocessed_photos(dirs)?
        .iter()
        .map(|p| pending(data::photo_id(p)))
        .collect();
    let conn = data::open_db(dirs)?;
    let mut stmt = conn.prepare(&format!(
        "select {ENTRY_COLUMNS} from receipt r order by r.date desc, r.time desc"
    ))?;
    for row in stmt.query_map([], entry)? {
        entries.push(row?);
    }
    Ok(entries)
}

pub fn detail(dirs: &Dirs, id: &str) -> Result<Option<Detail>> {
    let Some(path) = data::find_photo(dirs, id) else {
        return Ok(None);
    };
    let conn = data::open_db(dirs)?;
    let found = conn
        .query_row(
            &format!(
                "select {ENTRY_COLUMNS}, r.id, r.text, r.text_source, r.error
                 from receipt r where r.photo = ?1"
            ),
            [data::file_name(&path)],
            |row| {
                Ok((
                    entry(row)?,
                    row.get::<_, i64>(10)?,
                    row.get::<_, String>(11)?,
                    row.get::<_, String>(12)?,
                    row.get::<_, Option<String>>(13)?,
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
    let Some(path) = data::find_photo(dirs, id) else {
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
    let path = data::find_photo(dirs, id).ok_or_else(|| anyhow!("Unknown receipt"))?;
    if text.trim().is_empty() {
        bail!("The text is empty");
    }
    // Browsers send line breaks as CRLF.
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    std::fs::write(path.with_extension("txt"), text)?;
    data::process_photo(dirs, &mut None, &path)?;
    Ok(())
}
