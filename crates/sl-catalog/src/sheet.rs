//! Publisher spreadsheet import (KTD10). The first worksheet is read with
//! `calamine`; its header row names the columns and one column holds the file
//! name. Cells are untrusted text.

use crate::riff::{FieldCandidate, Source};
use sl_core::text::sanitize;
use std::collections::BTreeMap;
use std::path::Path;

/// Most rows read from one sheet.
const MAX_ROWS: usize = 5_000_000;
const MAX_COLUMNS: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub struct SheetRow {
    /// Zero-based position among the data rows.
    pub row_index: u64,
    pub filename: String,
    /// Column header to cell text, empty cells left out.
    pub fields: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sheet {
    pub headers: Vec<String>,
    pub rows: Vec<SheetRow>,
}

#[derive(Debug, thiserror::Error)]
pub enum SheetError {
    #[error("spreadsheet could not be opened: {0}")]
    Open(String),
    #[error("spreadsheet has no worksheet")]
    NoWorksheet,
    #[error("spreadsheet has no file name column")]
    NoFilenameColumn,
}

fn header_key(h: &str) -> String {
    h.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// Split delimited text into rows of cells, honouring double-quoted cells.
fn parse_delimited(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut cell = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    cell.push('"');
                    chars.next();
                } else {
                    quoted = false;
                }
            } else {
                cell.push(c);
            }
        } else if c == '"' && cell.is_empty() {
            quoted = true;
        } else if c == delimiter {
            row.push(std::mem::take(&mut cell));
        } else if c == '\n' {
            row.push(std::mem::take(&mut cell));
            rows.push(std::mem::take(&mut row));
        } else if c != '\r' {
            cell.push(c);
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows
}

/// Read every row of the first worksheet as optional cell text.
fn read_cells(path: &Path) -> Result<Vec<Vec<Option<String>>>, SheetError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(ext.as_str(), "csv" | "tsv" | "txt") {
        let bytes = std::fs::read(path).map_err(|e| SheetError::Open(e.to_string()))?;
        let text = String::from_utf8_lossy(&bytes);
        let delimiter = if ext == "csv" { ',' } else { '\t' };
        return Ok(parse_delimited(&text, delimiter)
            .into_iter()
            .take(MAX_ROWS)
            .map(|row| row.iter().map(|c| sanitize(c)).collect())
            .collect());
    }
    use calamine::{open_workbook_auto, Data, Reader};
    let mut workbook = open_workbook_auto(path).map_err(|e| SheetError::Open(e.to_string()))?;
    let range = workbook
        .worksheet_range_at(0)
        .ok_or(SheetError::NoWorksheet)?
        .map_err(|e| SheetError::Open(e.to_string()))?;
    let cell_text = |cell: &Data| -> Option<String> {
        match cell {
            Data::Empty | Data::Error(_) => None,
            Data::String(s) => sanitize(s),
            other => sanitize(&other.to_string()),
        }
    };
    Ok(range
        .rows()
        .take(MAX_ROWS)
        .map(|row| row.iter().map(cell_text).collect())
        .collect())
}

/// Read the first worksheet of an `.xls`, `.xlsx` or `.ods` file, or a
/// `.csv` / `.tsv` text file.
pub fn read_sheet(path: &Path) -> Result<Sheet, SheetError> {
    let cells = read_cells(path)?;
    let mut rows = cells.iter();
    let headers: Vec<String> = match rows.next() {
        Some(row) => row
            .iter()
            .take(MAX_COLUMNS)
            .map(|c| c.clone().unwrap_or_default())
            .collect(),
        None => return Err(SheetError::NoFilenameColumn),
    };
    let name_col = headers
        .iter()
        .position(|h| matches!(header_key(h).as_str(), "filename" | "file" | "name"))
        .ok_or(SheetError::NoFilenameColumn)?;
    let cell_text = |cell: &Option<String>| -> Option<String> { cell.clone() };

    let mut out = Vec::new();
    for row in rows {
        let Some(filename) = row.get(name_col).and_then(cell_text) else { continue };
        // Sheets sometimes carry a path: the catalog matches on the base name.
        let filename = filename
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&filename)
            .to_string();
        if filename.is_empty() {
            continue;
        }
        let mut fields = BTreeMap::new();
        for (i, cell) in row.iter().enumerate().take(headers.len()) {
            if i == name_col || headers[i].is_empty() {
                continue;
            }
            if let Some(text) = cell_text(cell) {
                fields.insert(headers[i].clone(), text);
            }
        }
        out.push(SheetRow { row_index: out.len() as u64, filename, fields });
    }
    Ok(Sheet { headers, rows: out })
}

/// Map spreadsheet columns onto catalog fields.
pub fn sheet_candidates(fields: &BTreeMap<String, String>) -> Vec<FieldCandidate> {
    let mut out = Vec::new();
    for (header, value) in fields {
        let key = header_key(header);
        let field = match key.as_str() {
            "description" | "bwdescription" | "longdescription" => "description".to_string(),
            "library" => "library".to_string(),
            "category" => "category".to_string(),
            "subcategory" => "sub_category".to_string(),
            "catid" => "cat_id".to_string(),
            "catshort" => "cat_short".to_string(),
            "categoryfull" => "category_full".to_string(),
            "fxname" => "fx_name".to_string(),
            "keywords" => "keywords".to_string(),
            "manufacturer" => "manufacturer".to_string(),
            "designer" => "designer".to_string(),
            "source" => "source".to_string(),
            "notes" => "notes".to_string(),
            "" => continue,
            other => format!("sheet_{}", other.chars().take(40).collect::<String>()),
        };
        if let Some(c) = FieldCandidate::new(&field, Source::Sheet, value) {
            if !out.contains(&c) {
                out.push(c);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delimited_text_honours_quotes() {
        let rows = parse_delimited("a,\"b, c\",\"say \"\"hi\"\"\"\r\n1,2,3\n", ',');
        assert_eq!(rows, vec![vec!["a", "b, c", "say \"hi\""], vec!["1", "2", "3"]]);
    }

    #[test]
    fn csv_sheet_maps_columns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.csv");
        std::fs::write(&path, "Filename,Description,CatID,Odd Column\nC:\\lib\\a.wav,soft spray,WATRSpry,x\n,skipped,,\n").unwrap();
        let sheet = read_sheet(&path).unwrap();
        assert_eq!(sheet.rows.len(), 1);
        assert_eq!(sheet.rows[0].filename, "a.wav");
        let c = sheet_candidates(&sheet.rows[0].fields);
        assert!(c.iter().any(|f| f.field == "cat_id" && f.value == "WATRSpry"));
        assert!(c.iter().any(|f| f.field == "sheet_oddcolumn" && f.value == "x"));
    }
}
