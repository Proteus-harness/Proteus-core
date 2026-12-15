//! Fixed-width CLI and topology tables. Both passes borrow repeatable rows.
use std::fmt::Write as _;

const COLUMN_SEPARATOR: &str = "  ";

pub(crate) fn write_table<'a, const N: usize>(
    out: &mut String,
    headers: [&str; N],
    rows: impl ExactSizeIterator<Item = [&'a str; N]> + Clone,
) {
    // Reserve the exact UTF-8 length only for a standalone table. Embedded
    // tables keep the growth policy of the surrounding topology report.
    let mut utf8_extra = out.is_empty().then_some(0usize);
    let mut measure_cell = |cell: &str| {
        let width = cell.chars().count();
        utf8_extra = utf8_extra.and_then(|bytes| bytes.checked_add(cell.len() - width));
        width
    };
    let mut widths = headers.map(&mut measure_cell);
    for row in rows.clone() {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(measure_cell(cell));
        }
    }

    let capacity = utf8_extra.and_then(|extra| {
        let separators = N.saturating_sub(1).checked_mul(COLUMN_SEPARATOR.len())?;
        let width = widths
            .iter()
            .try_fold(separators, |sum, width| sum.checked_add(*width))?;
        let lines = rows.len().checked_add(2)?; // header, rule, and data rows
        width
            .checked_mul(lines)?
            .checked_add(lines - 1)?
            .checked_add(extra)
    });
    if let Some(bytes) = capacity {
        let _ = out.try_reserve_exact(bytes);
    }
    push_table_row(out, &headers, &widths);
    out.push('\n');
    push_columns(out, widths.iter().copied(), |out, width| {
        out.extend(std::iter::repeat_n('-', width));
    });
    for row in rows {
        out.push('\n');
        push_table_row(out, &row, &widths);
    }
}

fn push_table_row<const N: usize>(out: &mut String, row: &[&str; N], widths: &[usize; N]) {
    push_columns(out, row.iter().zip(widths), |out, (&cell, &width)| {
        write!(out, "{cell:width$}").expect("writing to a String cannot fail");
    });
}

fn push_columns<T>(
    out: &mut String,
    columns: impl IntoIterator<Item = T>,
    mut push: impl FnMut(&mut String, T),
) {
    for (index, column) in columns.into_iter().enumerate() {
        if index != 0 {
            out.push_str(COLUMN_SEPARATOR);
        }
        push(out, column);
    }
}
