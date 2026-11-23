use anyhow::{Result, bail};
use std::path::PathBuf;

/// Usage: receipt [--text] <models-dir> <formats-dir> <photo or .txt>
/// A .txt file is parsed directly, so a misread receipt can be fixed by hand.
fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let show_text = args.first().is_some_and(|a| a == "--text");
    if show_text {
        args.remove(0);
    }
    let [models_dir, formats_dir, file] = args.as_slice() else {
        bail!("Usage: receipt [--text] <models-dir> <formats-dir> <photo or .txt>");
    };
    let formats = receipt::load_formats(formats_dir.as_ref())?;
    let file = PathBuf::from(file);
    let (text, receipt) = if file.extension().is_some_and(|ext| ext == "txt") {
        let text = std::fs::read_to_string(&file)?;
        let receipt = receipt::parse(&text, &formats);
        (text, receipt)
    } else {
        let ocr = receipt::Ocr::load(models_dir.as_ref())?;
        receipt::read_receipt(&ocr, &receipt::load_photo(&file)?, &formats)?
    };
    if show_text {
        println!("{text}");
    }
    let receipt = match receipt {
        Ok(receipt) => receipt,
        Err(e) if show_text => return Err(e),
        Err(e) => bail!("{e}. OCR text:\n{text}"),
    };
    let when = match (receipt.date, receipt.time) {
        (Some(d), Some(t)) => format!("{d} {t}"),
        (Some(d), None) => d.to_string(),
        _ => "no date".to_string(),
    };
    println!("{} {when}, paid: {:?}", receipt.shop, receipt.payment);
    for item in &receipt.items {
        let article = item.article.as_deref().unwrap_or("");
        println!(
            "{:8.2} {article:>8} {}",
            item.cents as f64 / 100.0,
            item.name
        );
    }
    let items = receipt.items_cents() as f64 / 100.0;
    match receipt.total_cents {
        _ if receipt.is_balanced() => println!("Total {items:.2} (matches items)"),
        Some(total) if show_text => println!(
            "Total {:.2}, but items add up to {items:.2}",
            total as f64 / 100.0
        ),
        Some(total) => println!(
            "Total {:.2}, but items add up to {items:.2}. OCR text:\n{text}",
            total as f64 / 100.0
        ),
        None => println!("No total found. OCR text:\n{text}"),
    }
    Ok(())
}
