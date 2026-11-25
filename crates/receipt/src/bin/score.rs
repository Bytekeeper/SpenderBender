//! Measures OCR and shop formats against hand-checked receipts.
//!
//! Usage: score [-v] [--cached] <models-dir> <formats-dir> <truth-dir> <photos-dir>
//!
//! The truth dir holds one `<photo id prefix>.txt` per receipt: a line `total 12.34`, then one
//! line per item, `price<TAB>name`. An item counts as read when price and name both match, in
//! receipt order. `--cached` parses the stored `<photo>.ocr.txt` instead of running OCR, to
//! check format changes quickly. `-v` lists the items that were missed or made up.

use anyhow::{Context, Result, bail};
use std::path::Path;

struct Truth {
    total_cents: i64,
    items: Vec<(i64, String)>,
}

fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut flag = |name: &str| {
        let found = args.iter().any(|a| a == name);
        args.retain(|a| a != name);
        found
    };
    let (verbose, cached) = (flag("-v"), flag("--cached"));
    let [models_dir, formats_dir, truth_dir, photos_dir] = args.as_slice() else {
        bail!("Usage: score [-v] [--cached] <models-dir> <formats-dir> <truth-dir> <photos-dir>");
    };
    let formats = receipt::load_formats(formats_dir.as_ref())?;
    let ocr = if cached {
        None
    } else {
        Some(receipt::Ocr::load(models_dir.as_ref())?)
    };
    let mut truths: Vec<_> = std::fs::read_dir(truth_dir)?.collect::<Result<_, _>>()?;
    truths.sort_by_key(|e| e.file_name());
    let (mut read, mut expected, mut made_up, mut totals) = (0, 0, 0, 0);
    for entry in &truths {
        let id = entry
            .file_name()
            .to_string_lossy()
            .trim_end_matches(".txt")
            .to_string();
        let truth = load_truth(&entry.path())?;
        let photo = find_photo(Path::new(photos_dir), &id)?;
        let text = match &ocr {
            Some(ocr) => receipt::read_receipt(ocr, &receipt::load_photo(&photo)?, &formats)?.0,
            None => std::fs::read_to_string(photo.with_extension("ocr.txt"))?,
        };
        let parsed = receipt::parse(&text, &formats);
        let items: Vec<(i64, String)> = parsed
            .as_ref()
            .map(|r| r.items.iter().map(|i| (i.cents, i.name.clone())).collect())
            .unwrap_or_default();
        let total_ok = parsed
            .as_ref()
            .is_ok_and(|r| r.total_cents == Some(truth.total_cents));
        let matched = align(&truth.items, &items);
        let correct = matched.len();
        println!(
            "{id}  {correct:>3} of {:>3} items, {:>2} made up, total {}",
            truth.items.len(),
            items.len() - correct,
            if total_ok { "ok" } else { "wrong" }
        );
        if verbose {
            let found_truth: Vec<usize> = matched.iter().map(|m| m.0).collect();
            let found_ocr: Vec<usize> = matched.iter().map(|m| m.1).collect();
            for (i, (cents, name)) in truth.items.iter().enumerate() {
                if !found_truth.contains(&i) {
                    println!("    missed  {:>7.2}  {name}", *cents as f64 / 100.0);
                }
            }
            for (j, (cents, name)) in items.iter().enumerate() {
                if !found_ocr.contains(&j) {
                    println!("    made up {:>7.2}  {name}", *cents as f64 / 100.0);
                }
            }
        }
        read += correct;
        expected += truth.items.len();
        made_up += items.len() - correct;
        totals += usize::from(total_ok);
    }
    println!(
        "All: {read} of {expected} items read ({:.1} %), {made_up} made up, {totals} of {} totals",
        100.0 * read as f64 / expected.max(1) as f64,
        truths.len()
    );
    Ok(())
}

fn load_truth(path: &Path) -> Result<Truth> {
    let text = std::fs::read_to_string(path)?;
    let mut lines = text.lines();
    let total = lines
        .next()
        .and_then(|l| l.strip_prefix("total "))
        .with_context(|| format!("{}: first line must be `total <amount>`", path.display()))?;
    let cents = |s: &str| -> Result<i64> { Ok((s.trim().parse::<f64>()? * 100.0).round() as i64) };
    let items = lines
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let (price, name) = l.split_once('\t').context("item line without a tab")?;
            Ok((cents(price)?, name.to_string()))
        })
        .collect::<Result<_>>()
        .with_context(|| path.display().to_string())?;
    Ok(Truth {
        total_cents: cents(total)?,
        items,
    })
}

fn find_photo(dir: &Path, id: &str) -> Result<std::path::PathBuf> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if name.starts_with(id) && (name.ends_with(".jpg") || name.ends_with(".png")) {
            return Ok(path);
        }
    }
    bail!("No photo for {id} in {}", dir.display())
}

/// The most items that match in receipt order, as pairs of (truth index, read index).
fn align(truth: &[(i64, String)], read: &[(i64, String)]) -> Vec<(usize, usize)> {
    let same = |i: usize, j: usize| truth[i].0 == read[j].0 && similar(&truth[i].1, &read[j].1);
    let (n, m) = (truth.len(), read.len());
    // best[i][j]: most matches among truth[i..] and read[j..].
    let mut best = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            best[i][j] = (best[i + 1][j].max(best[i][j + 1])).max(if same(i, j) {
                best[i + 1][j + 1] + 1
            } else {
                0
            });
        }
    }
    let (mut i, mut j, mut pairs) = (0, 0, Vec::new());
    while i < n && j < m {
        if same(i, j) && best[i][j] == best[i + 1][j + 1] + 1 {
            pairs.push((i, j));
            (i, j) = (i + 1, j + 1);
        } else if best[i][j] == best[i + 1][j] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

/// Names match if at most a third of their letters differ; OCR damages a few letters, while a
/// price paired with the wrong line has a different name altogether.
fn similar(a: &str, b: &str) -> bool {
    let norm = |s: &str| -> Vec<char> {
        // The article number sometimes ends up in the name.
        let s = s.trim_start_matches(|c: char| c.is_ascii_digit()).trim();
        s.to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect()
    };
    let (a, b) = (norm(a), norm(b));
    let longest = a.len().max(b.len());
    longest == 0 || edit_distance(&a, &b) * 3 <= longest
}

fn edit_distance(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let next = (row[j] + 1)
                .min(row[j + 1] + 1)
                .min(diagonal + usize::from(ca != cb));
            diagonal = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_only_items_with_the_right_line_and_price() {
        let item = |cents: i64, name: &str| (cents, name.to_string());
        let truth = [
            item(89, "Backerbsen"),
            item(169, "Semmelbrösel"),
            item(259, "Bergbauernkäse"),
        ];
        // OCR damage in names is fine; a price from the next line is not.
        let read = [
            item(89, "191514 Backerbsen"),
            item(259, "Semmeibrdsel"),
            item(259, "Bergbauernkase"),
        ];
        assert_eq!(align(&truth, &read), [(0, 0), (2, 2)]);
    }
}
