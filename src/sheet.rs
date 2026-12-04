//! Read-only spreadsheet parsing: `.xlsx` / `.xlsm` (OOXML) and plain
//! `.csv` / `.tsv` text tables.
//!
//! Both produce the same grid payload, which the webview draws as a virtual
//! sheet with sticky headers. Formulas are not evaluated: the cached value
//! stored by Excel is shown instead, while the formula text travels along for
//! a cell tooltip.

use crate::error::{ApiError, ApiResult};
use crate::pack::{self, attr, attr_q, resolve_entry, Zip};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;

const MAX_SHEETS: usize = 12;
const MAX_ROWS: usize = 5000;
const MAX_COLS: usize = 200;
const MAX_CELLS: usize = 60_000;
const MAX_CELL_CHARS: usize = 2_000;

pub fn open(path: &Path) -> ApiResult<Value> {
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        return Err(ApiError::bad_request("这是一个文件夹"));
    }
    pack::check_file(meta.len())?;
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let data = std::fs::read(path)?;
    let mut doc = match ext.as_str() {
        "csv" | "tsv" => read_csv(path, &ext)?,
        "xlsx" | "xlsm" => {
            if !data.starts_with(b"PK\x03\x04") {
                return Err(ApiError::new(415, "不是有效的 Excel 工作簿"));
            }
            read_xlsx(&data)?
        }
        _ => return Err(ApiError::new(415, "不支持的表格格式")),
    };
    if let Value::Object(map) = &mut doc {
        map.insert("size".to_string(), json!(meta.len()));
        map.insert("mtime".to_string(), json!(crate::fsutil::mtime_ms(&meta)));
    }
    Ok(doc)
}

// ---------------------------------------------------------------- xlsx

fn read_xlsx(data: &[u8]) -> ApiResult<Value> {
    let zip = Zip::new(data);
    let workbook = zip
        .entry("xl/workbook.xml")
        .ok_or_else(|| ApiError::new(415, "无法读取工作簿（不是有效的 .xlsx）"))?;
    let rels = zip
        .entry("xl/_rels/workbook.xml.rels")
        .map(|bytes| pack::relationships(&bytes))
        .unwrap_or_default();
    let shared = zip
        .entry("xl/sharedStrings.xml")
        .map(|bytes| parse_shared_strings(&bytes))
        .unwrap_or_default();
    let styles = zip
        .entry("xl/styles.xml")
        .map(|bytes| parse_styles(&bytes))
        .unwrap_or_default();

    let (sheets, date1904) = parse_workbook(&workbook);
    if sheets.is_empty() {
        return Err(ApiError::new(415, "工作簿中没有工作表"));
    }

    let mut out = Vec::new();
    let mut warnings = Vec::new();
    if sheets.len() > MAX_SHEETS {
        warnings.push(format!("工作表较多，仅显示前 {} 个", MAX_SHEETS));
    }
    for (name, rid) in sheets.iter().take(MAX_SHEETS) {
        let Some(target) = rels.get(rid) else { continue };
        let Some(entry) = resolve_entry("xl", target) else { continue };
        let Some(bytes) = zip.entry(&entry) else { continue };
        let mut grid = parse_sheet(&bytes, &shared, &styles, date1904);
        grid.name = name.clone();
        if grid.truncated && !warnings.iter().any(|item| item.contains("行列")) {
            warnings.push(format!("部分工作表超过 {} 行 / {} 列，已截断", MAX_ROWS, MAX_COLS));
        }
        out.push(grid.into_json());
    }
    if out.is_empty() {
        return Err(ApiError::new(415, "无法读取工作表内容"));
    }

    Ok(json!({
        "format": "xlsx",
        "sheets": out,
        "warnings": warnings,
    }))
}

/// `<sheets><sheet name="Sheet1" sheetId="1" r:id="rId1"/></sheets>`
fn parse_workbook(xml: &[u8]) -> (Vec<(String, String)>, bool) {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut sheets = Vec::new();
    let mut date1904 = false;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_string();
                if name == "sheet" {
                    let label = attr(&e, "name").unwrap_or_else(|| "Sheet".to_string());
                    let rid = attr_q(&e, "r:id").unwrap_or_default();
                    if !rid.is_empty() {
                        sheets.push((label, rid));
                    }
                } else if name == "workbookPr" {
                    date1904 = attr(&e, "date1904")
                        .map(|value| matches!(value.as_str(), "1" | "true"))
                        .unwrap_or(false);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    (sheets, date1904)
}

fn parse_shared_strings(xml: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    let mut in_text = false;
    let mut skip = 0usize;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "si" => current = Some(String::new()),
                    "rPh" | "phoneticPr" => skip += 1,
                    "t" if skip == 0 => in_text = true,
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "si" => {
                        out.push(current.take().unwrap_or_default());
                    }
                    "rPh" | "phoneticPr" => skip = skip.saturating_sub(1),
                    "t" => in_text = false,
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if in_text && skip == 0 {
                    if let Some(text) = current.as_mut() {
                        let value = e.xml_content(XmlVersion::Implicit1_0);
                        if text.len() < MAX_CELL_CHARS {
                            text.push_str(&value);
                        }
                    }
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_text && skip == 0 {
                    if let Some(text) = current.as_mut() {
                        if text.len() < MAX_CELL_CHARS {
                            pack::push_ref(text, &e);
                        }
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

#[derive(Clone, Copy, Default)]
struct Xf {
    bold: bool,
    align: Option<&'static str>,
    kind: NumberKind,
}

#[derive(Clone, Copy, PartialEq)]
enum NumberKind {
    General,
    Date,
    Time,
    Percent,
    Text,
}

impl Default for NumberKind {
    fn default() -> Self {
        Self::General
    }
}

fn parse_styles(xml: &[u8]) -> Vec<Xf> {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut fonts: Vec<bool> = Vec::new();
    let mut font_bold = false;
    let mut xfs: Vec<Xf> = Vec::new();
    let mut current_xf: Option<usize> = None;
    let mut in_fonts = 0usize;
    let mut in_cell_xfs = 0usize;
    let mut custom: HashMap<u32, String> = HashMap::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "fonts" => in_fonts += 1,
                    "font" if in_fonts > 0 => font_bold = false,
                    "b" if in_fonts > 0 => font_bold = flag(&e),
                    "cellXfs" => in_cell_xfs += 1,
                    "xf" if in_cell_xfs > 0 => {
                        let font_id = attr(&e, "fontId")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        let num_fmt = attr(&e, "numFmtId")
                            .and_then(|value| value.parse::<u32>().ok())
                            .unwrap_or(0);
                        xfs.push(Xf {
                            bold: fonts.get(font_id).copied().unwrap_or(false),
                            align: None,
                            kind: number_kind(num_fmt, custom.get(&num_fmt).map(String::as_str)),
                        });
                        current_xf = Some(xfs.len() - 1);
                    }
                    "alignment" => {
                        if let Some(index) = current_xf {
                            if let Some(horizontal) = attr(&e, "horizontal") {
                                xfs[index].align = match horizontal.as_str() {
                                    "center" | "centerContinuous" => Some("center"),
                                    "right" => Some("right"),
                                    "left" => Some("left"),
                                    _ => None,
                                };
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "font" if in_fonts > 0 => fonts.push(false),
                    "b" if in_fonts > 0 => font_bold = true,
                    "xf" if in_cell_xfs > 0 => {
                        let font_id = attr(&e, "fontId")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        let num_fmt = attr(&e, "numFmtId")
                            .and_then(|value| value.parse::<u32>().ok())
                            .unwrap_or(0);
                        xfs.push(Xf {
                            bold: fonts.get(font_id).copied().unwrap_or(false),
                            align: None,
                            kind: number_kind(num_fmt, custom.get(&num_fmt).map(String::as_str)),
                        });
                        current_xf = Some(xfs.len() - 1);
                    }
                    "alignment" => {
                        if let Some(index) = current_xf {
                            if let Some(horizontal) = attr(&e, "horizontal") {
                                xfs[index].align = match horizontal.as_str() {
                                    "center" | "centerContinuous" => Some("center"),
                                    "right" => Some("right"),
                                    "left" => Some("left"),
                                    _ => None,
                                };
                            }
                        }
                    }
                    "numFmt" => {
                        if let (Some(id), Some(code)) =
                            (attr(&e, "numFmtId"), attr(&e, "formatCode"))
                        {
                            if let Ok(id) = id.parse::<u32>() {
                                custom.insert(id, code);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "fonts" => in_fonts = in_fonts.saturating_sub(1),
                    "font" if in_fonts > 0 => fonts.push(font_bold),
                    "cellXfs" => {
                        in_cell_xfs = in_cell_xfs.saturating_sub(1);
                        current_xf = None;
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    xfs
}

fn flag(e: &BytesStart) -> bool {
    match attr(e, "val") {
        Some(value) => !matches!(value.as_str(), "0" | "false"),
        None => true,
    }
}

fn number_kind(id: u32, custom: Option<&str>) -> NumberKind {
    // 18-21, 45-47 are built-in time formats; the remaining ranges cover dates.
    if matches!(id, 18..=21 | 45..=47) {
        return NumberKind::Time;
    }
    if matches!(id, 14..=17 | 22 | 27..=36 | 50..=58) {
        return NumberKind::Date;
    }
    if matches!(id, 9 | 10) {
        return NumberKind::Percent;
    }
    if id == 49 || id == 0 {
        return NumberKind::General;
    }
    let Some(code) = custom else { return NumberKind::General };
    let lower = code.to_ascii_lowercase();
    let has_date = lower.contains('y') || lower.contains('d');
    let has_time = lower.contains('h') || lower.contains("ss");
    if has_date && has_time {
        NumberKind::Date
    } else if has_date {
        NumberKind::Date
    } else if has_time {
        NumberKind::Time
    } else if lower.contains('%') {
        NumberKind::Percent
    } else if lower.contains('@') {
        NumberKind::Text
    } else {
        NumberKind::General
    }
}

struct Grid {
    name: String,
    cols: Vec<u32>,
    cells: HashMap<(u32, u32), Cell>,
    merges: Vec<(u32, u32, u32, u32)>,
    max_row: u32,
    max_col: u32,
    truncated: bool,
}

struct Cell {
    text: String,
    bold: bool,
    align: Option<&'static str>,
    numeric: bool,
    span: (u32, u32),
    formula: String,
    shared: bool,
}

impl Grid {
    fn into_json(self) -> Value {
        let rows_count = self.max_row.min(MAX_ROWS as u32) as usize;
        let cols_count = self.max_col.min(MAX_COLS as u32) as usize;
        let mut rows: Vec<Value> = Vec::with_capacity(rows_count);
        for row in 1..=rows_count as u32 {
            let mut line = Vec::with_capacity(cols_count);
            for col in 1..=cols_count as u32 {
                let cell = self.cells.get(&(row, col));
                line.push(match cell {
                    None => Value::Null,
                    Some(cell) => {
                        let mut map = Map::new();
                        map.insert("v".to_string(), json!(cell.text));
                        if cell.bold {
                            map.insert("b".to_string(), json!(true));
                        }
                        if let Some(align) = cell.align {
                            map.insert("a".to_string(), json!(align));
                        }
                        if cell.numeric {
                            map.insert("n".to_string(), json!(true));
                        }
                        if cell.span.0 > 1 {
                            map.insert("cs".to_string(), json!(cell.span.0));
                        }
                        if cell.span.1 > 1 {
                            map.insert("rs".to_string(), json!(cell.span.1));
                        }
                        if !cell.formula.is_empty() {
                            map.insert("f".to_string(), json!(cell.formula));
                            if cell.shared {
                                map.insert("fs".to_string(), json!(true));
                            }
                        }
                        Value::Object(map)
                    }
                });
            }
            rows.push(Value::Array(line));
        }
        let merges: Vec<Value> = self
            .merges
            .iter()
            .map(|(r1, c1, r2, c2)| json!([r1, c1, r2, c2]))
            .collect();
        json!({
            "name": self.name,
            "cols": self.cols,
            "rows": rows,
            "merges": merges,
            "truncated": self.truncated,
        })
    }
}

fn parse_sheet(xml: &[u8], shared: &[String], styles: &[Xf], date1904: bool) -> Grid {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut grid = Grid {
        name: String::new(),
        cols: Vec::new(),
        cells: HashMap::new(),
        merges: Vec::new(),
        max_row: 0,
        max_col: 0,
        truncated: false,
    };

    let mut row_index = 0u32;
    let mut col_index = 0u32;
    let mut in_row = false;
    let mut style_index = 0usize;
    let mut cell_type = String::new();
    let mut value_text = String::new();
    let mut in_value = false;
    let mut in_inline = false;
    let mut in_inline_text = false;
    let mut cells_used = 0usize;
    let mut formula_text = String::new();
    let mut in_formula = false;
    let mut formula_shared = false;
    let mut formula_si = String::new();
    let mut shared_masters: HashMap<String, String> = HashMap::new();
    let mut shared_pending: Vec<((u32, u32), String)> = Vec::new();
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "row" => {
                        in_row = true;
                        row_index = attr(&e, "r")
                            .and_then(|value| value.parse::<u32>().ok())
                            .unwrap_or(row_index + 1);
                        col_index = 0;
                    }
                    "c" => {
                        value_text.clear();
                        formula_text.clear();
                        formula_shared = false;
                        formula_si.clear();
                        cell_type = attr(&e, "t").unwrap_or_default();
                        style_index = attr(&e, "s")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        if let Some((row, col)) =
                            attr(&e, "r").and_then(|reference| parse_ref(&reference))
                        {
                            row_index = row;
                            col_index = col;
                        }
                    }
                    "v" => in_value = true,
                    "f" => {
                        in_formula = true;
                        formula_shared = attr(&e, "t").as_deref() == Some("shared");
                        formula_si = attr(&e, "si").unwrap_or_default();
                    }
                    "is" => in_inline = true,
                    "t" if in_inline => in_inline_text = true,
                    "col" => {
                        let width = attr(&e, "width")
                            .and_then(|value| value.parse::<f64>().ok())
                            .unwrap_or(8.43);
                        let min = attr(&e, "min")
                            .and_then(|value| value.parse::<u32>().ok())
                            .unwrap_or(1);
                        let max = attr(&e, "max")
                            .and_then(|value| value.parse::<u32>().ok())
                            .unwrap_or(min);
                        let px = (width * 7.0 + 5.0).round().clamp(40.0, 600.0) as u32;
                        for col in min..=max.min(MAX_COLS as u32) {
                            if grid.cols.len() < col as usize {
                                grid.cols.resize(col as usize, 88);
                            }
                            grid.cols[col as usize - 1] = px;
                        }
                    }
                    "mergeCell" => {
                        if let Some(reference) = attr(&e, "ref") {
                            if let Some((a, b)) = reference.split_once(':') {
                                if let (Some((r1, c1)), Some((r2, c2))) =
                                    (parse_ref(a), parse_ref(b))
                                {
                                    grid.merges.push((r1, c1, r2, c2));
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "f" => {
                        // `<f t="shared" si="0"/>` on the followers of a shared formula.
                        formula_shared = attr(&e, "t").as_deref() == Some("shared");
                        formula_si = attr(&e, "si").unwrap_or_default();
                    }
                    "mergeCell" => {
                        if let Some(reference) = attr(&e, "ref") {
                            if let Some((a, b)) = reference.split_once(':') {
                                if let (Some((r1, c1)), Some((r2, c2))) =
                                    (parse_ref(a), parse_ref(b))
                                {
                                    grid.merges.push((r1, c1, r2, c2));
                                }
                            }
                        }
                    }
                    "col" => {
                        let width = attr(&e, "width")
                            .and_then(|value| value.parse::<f64>().ok())
                            .unwrap_or(8.43);
                        let min = attr(&e, "min")
                            .and_then(|value| value.parse::<u32>().ok())
                            .unwrap_or(1);
                        let max = attr(&e, "max")
                            .and_then(|value| value.parse::<u32>().ok())
                            .unwrap_or(min);
                        let px = (width * 7.0 + 5.0).round().clamp(40.0, 600.0) as u32;
                        for col in min..=max.min(MAX_COLS as u32) {
                            if grid.cols.len() < col as usize {
                                grid.cols.resize(col as usize, 88);
                            }
                            grid.cols[col as usize - 1] = px;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "row" => in_row = false,
                    "v" => in_value = false,
                    "f" => in_formula = false,
                    "is" => in_inline = false,
                    "t" => in_inline_text = false,
                    "c" => {
                        if !in_row {
                            row_index += 1;
                        }
                        let raw = value_text.trim().to_string();
                        let xf = styles.get(style_index).copied().unwrap_or_default();
                        let mut numeric = false;
                        let mut text = match cell_type.as_str() {
                            "s" => raw
                                .parse::<usize>()
                                .ok()
                                .and_then(|index| shared.get(index).cloned())
                                .unwrap_or_default(),
                            "b" => {
                                if raw == "1" { "TRUE".to_string() } else { "FALSE".to_string() }
                            }
                            "inlineStr" | "str" => raw.clone(),
                            _ => {
                                numeric = !raw.is_empty();
                                raw.clone()
                            }
                        };
                        if text.chars().count() > MAX_CELL_CHARS {
                            text.truncate(MAX_CELL_CHARS);
                            text.push('…');
                        }
                        let mut formula = formula_text.trim().to_string();
                        if formula.chars().count() > MAX_CELL_CHARS {
                            formula.truncate(MAX_CELL_CHARS);
                            formula.push('…');
                        }
                        let has_formula = !formula.is_empty() || formula_shared;
                        if text.is_empty() && !has_formula {
                            col_index += 1;
                            continue;
                        }
                        if numeric {
                            match xf.kind {
                                NumberKind::Date => text = excel_date(&raw, date1904, false),
                                NumberKind::Time => text = excel_date(&raw, date1904, true),
                                NumberKind::Percent => {
                                    if let Ok(value) = raw.parse::<f64>() {
                                        text = format!("{}%", trim_number(value * 100.0));
                                        numeric = false;
                                    }
                                }
                                _ => text = trim_number(raw.parse().unwrap_or(0.0)),
                            }
                        }
                        if row_index > MAX_ROWS as u32 || col_index > MAX_COLS as u32 {
                            grid.truncated = true;
                            col_index += 1;
                            continue;
                        }
                        if cells_used >= MAX_CELLS {
                            grid.truncated = true;
                            col_index += 1;
                            continue;
                        }
                        cells_used += 1;
                        let key = (row_index, col_index);
                        grid.max_row = grid.max_row.max(row_index);
                        grid.max_col = grid.max_col.max(col_index);
                        if formula_shared {
                            if formula.is_empty() {
                                if !formula_si.is_empty() {
                                    shared_pending.push((key, formula_si.clone()));
                                }
                            } else if !formula_si.is_empty() {
                                shared_masters.insert(formula_si.clone(), formula.clone());
                            }
                        }
                        grid.cells.insert(
                            key,
                            Cell {
                                text,
                                bold: xf.bold,
                                align: xf.align,
                                numeric,
                                span: (1, 1),
                                formula,
                                shared: formula_shared,
                            },
                        );
                        col_index += 1;
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if in_formula && formula_text.len() < MAX_CELL_CHARS * 4 {
                    let value = e.xml_content(XmlVersion::Implicit1_0);
                    formula_text.push_str(&value);
                } else if (in_value || in_inline_text) && value_text.len() < MAX_CELL_CHARS * 4 {
                    let value = e.xml_content(XmlVersion::Implicit1_0);
                    value_text.push_str(&value);
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_formula {
                    pack::push_ref(&mut formula_text, &e);
                } else if in_value || in_inline_text {
                    pack::push_ref(&mut value_text, &e);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }

    // Followers of a shared formula carry only `si`; borrow the master's text
    // so the tooltip still has something to show. References are not shifted.
    for (key, si) in shared_pending {
        if let Some(cell) = grid.cells.get_mut(&key) {
            if let Some(master) = shared_masters.get(&si) {
                cell.formula = master.clone();
            }
        }
    }

    // Apply merges: the anchor keeps the text and a span, covered cells vanish.
    for (r1, c1, r2, c2) in grid.merges.clone() {
        let rows = r2.saturating_sub(r1) + 1;
        let cols = c2.saturating_sub(c1) + 1;
        if let Some(cell) = grid.cells.get_mut(&(r1, c1)) {
            cell.span = (cols, rows);
        }
        for row in r1..=r2 {
            for col in c1..=c2 {
                if (row, col) != (r1, c1) {
                    grid.cells.remove(&(row, col));
                }
            }
        }
    }
    grid.max_row = grid.max_row.max(1);
    grid.max_col = grid.max_col.max(1);
    grid
}

/// `AB12` -> (12, 28)
fn parse_ref(reference: &str) -> Option<(u32, u32)> {
    let mut col = 0u32;
    let mut row = 0u32;
    let mut seen_digit = false;
    for ch in reference.chars() {
        match ch {
            'A'..='Z' | 'a'..='z' => {
                if seen_digit {
                    return None;
                }
                col = col * 26 + (ch.to_ascii_uppercase() as u32 - 'A' as u32 + 1);
            }
            '0'..='9' => {
                seen_digit = true;
                row = row * 10 + (ch as u32 - '0' as u32);
            }
            _ => return None,
        }
    }
    if row == 0 || col == 0 {
        return None;
    }
    Some((row, col))
}

fn trim_number(value: f64) -> String {
    if !value.is_finite() {
        return String::new();
    }
    if value == 0.0 {
        return "0".to_string();
    }
    let abs = value.abs();
    if abs >= 1e15 || abs < 1e-9 {
        return format!("{:e}", value);
    }
    if (value - value.round()).abs() < 1e-9 {
        return format!("{}", value.round() as i64);
    }
    let mut text = format!("{:.6}", value);
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

/// Excel serial date -> `YYYY-MM-DD` (or `HH:MM` / `HH:MM:SS` for time cells).
fn excel_date(raw: &str, date1904: bool, time_only: bool) -> String {
    let Ok(serial) = raw.parse::<f64>() else { return raw.to_string() };
    if serial < 0.0 {
        return raw.to_string();
    }
    let mut days = serial.floor() as i64;
    if date1904 {
        days += 1462;
    }
    let seconds = ((serial - serial.floor()) * 86_400.0).round() as i64;
    let hh = (seconds / 3600) % 24;
    let mm = (seconds / 60) % 60;
    let ss = seconds % 60;
    let clock = if ss == 0 {
        format!("{:02}:{:02}", hh, mm)
    } else {
        format!("{:02}:{:02}:{:02}", hh, mm, ss)
    };
    if time_only {
        return clock;
    }
    let (year, month, day) = civil_from_days(days - 25_569);
    if serial.fract() > 0.0 {
        format!("{:04}-{:02}-{:02} {}", year, month, day, clock)
    } else {
        format!("{:04}-{:02}-{:02}", year, month, day)
    }
}

/// Howard Hinnant's days-from-civil, inverted.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------------------------------------------------------------- csv

fn read_csv(path: &Path, ext: &str) -> ApiResult<Value> {
    let file = crate::fsutil::read_text_file(path)?;
    let text = file.content;
    let delimiter = if ext == "tsv" {
        b'\t'
    } else {
        sniff_delimiter(&text)
    };
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    let mut truncated = false;

    while let Some(ch) = chars.next() {
        if quoted {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() => quoted = true,
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                push_row(&mut rows, &mut row, &mut truncated);
            }
            '\n' => {
                row.push(std::mem::take(&mut field));
                push_row(&mut rows, &mut row, &mut truncated);
            }
            value if value as u32 == delimiter as u32 => {
                row.push(std::mem::take(&mut field));
            }
            value => field.push(value),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        push_row(&mut rows, &mut row, &mut truncated);
    }

    let widths = column_count(&rows).min(MAX_COLS);
    for row in &mut rows {
        row.resize(widths, String::new());
        if row.len() > MAX_COLS {
            row.truncate(MAX_COLS);
            truncated = true;
        }
    }
    let data: Vec<Value> = rows
        .iter()
        .map(|row| {
            Value::Array(
                row.iter()
                    .map(|value| {
                        if value.is_empty() {
                            Value::Null
                        } else if looks_numeric(value) {
                            json!({ "v": value, "n": true })
                        } else {
                            json!({ "v": value })
                        }
                    })
                    .collect(),
            )
        })
        .collect();

    let mut warnings = Vec::new();
    if truncated {
        warnings.push(format!("表格较大，仅显示前 {} 行 / {} 列", MAX_ROWS, MAX_COLS));
    }
    Ok(json!({
        "format": if ext == "tsv" { "tsv" } else { "csv" },
        "sheets": [{
            "name": crate::fsutil::path_string(path)
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or("CSV")
                .to_string(),
            "cols": [],
            "rows": data,
            "merges": [],
            "truncated": truncated,
        }],
        "warnings": warnings,
    }))
}

fn push_row(rows: &mut Vec<Vec<String>>, row: &mut Vec<String>, truncated: &mut bool) {
    if row.iter().all(|field| field.trim().is_empty()) {
        row.clear();
        return;
    }
    if rows.len() >= MAX_ROWS {
        *truncated = true;
        row.clear();
        return;
    }
    rows.push(std::mem::take(row));
}

fn column_count(rows: &[Vec<String>]) -> usize {
    rows.iter().map(Vec::len).max().unwrap_or(0)
}

/// Right-align plain numbers; keep codes such as `00123` or `12-34` as text.
fn looks_numeric(value: &str) -> bool {
    let text = value.trim();
    if text.is_empty() {
        return false;
    }
    let mut digits = 0usize;
    let mut dots = 0usize;
    for (index, ch) in text.chars().enumerate() {
        match ch {
            '0'..='9' => digits += 1,
            '.' => dots += 1,
            '-' if index == 0 => {}
            _ => return false,
        }
    }
    if digits == 0 || dots > 1 {
        return false;
    }
    // Preserve leading zeros (codes, phone numbers, postal codes).
    let body = text.trim_start_matches('-');
    if body.len() > 1 && body.starts_with('0') && !body.starts_with("0.") {
        return false;
    }
    true
}

fn sniff_delimiter(text: &str) -> u8 {    let sample: String = text.chars().take(8192).collect();
    let mut best = (b',', 0usize);
    for candidate in [b',', b'\t', b';'] {
        let mut count = 0usize;
        let mut quoted = false;
        for ch in sample.chars() {
            if ch == '"' {
                quoted = !quoted;
            } else if !quoted && ch as u32 == candidate as u32 {
                count += 1;
            }
        }
        if count > best.1 {
            best = (candidate, count);
        }
    }
    best.0
}
