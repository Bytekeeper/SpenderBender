//! Writes a report as an Excel workbook.

use crate::report::Aggregate;
use anyhow::Result;
use rust_xlsxwriter::{Color, Format, Workbook};

/// A summary sheet over the whole period and one sheet with each month's groups.
pub fn xlsx(result: &Aggregate) -> Result<Vec<u8>> {
    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet().set_name("Summary")?;
    let currency_format = Format::new().set_num_format("#,##0.00 [$€];[RED]-#,##0.00 [$€]");
    let month_format = Format::new()
        .set_bold()
        .set_font_color(Color::Blue)
        .set_font_size(20);
    worksheet.set_column_format(0, &currency_format)?;
    worksheet.set_column_format(1, &currency_format)?;
    worksheet.write_string(
        0,
        0,
        format!(
            "Summary of spending and revenue from {} to {} ({} days)",
            result.start,
            result.end,
            result.days()
        ),
    )?;
    let mut row = 1;
    for (group, amount) in &result.stats_summary {
        worksheet.write_number(row, 0, *amount)?;
        worksheet.write_number(row, 1, result.per_month(*amount))?;
        worksheet.write_string(row, 2, group)?;
        row += 1;
    }
    worksheet.autofit();
    let worksheet = workbook.add_worksheet().set_name("Monthly Summary")?;
    worksheet.set_column_format(0, &currency_format)?;
    row = 0;
    for (month, groups) in &result.stats_monthly {
        worksheet.write_string_with_format(row, 0, month.to_string(), &month_format)?;
        worksheet.set_row_height(row, 24)?;
        row += 1;
        // Spending first, then income.
        let spending = groups.iter().filter(|(_, a)| *a < 0.0);
        for (group, amount) in spending.chain(groups.iter().filter(|(_, a)| *a >= 0.0)) {
            worksheet.write_number(row, 0, *amount)?;
            worksheet.write_string(row, 1, group)?;
            row += 1;
        }
        row += 1;
    }
    worksheet.autofit();
    Ok(workbook.save_to_buffer()?)
}
