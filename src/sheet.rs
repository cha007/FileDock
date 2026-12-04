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
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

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
        "xls" => read_xls(&data)?,
        _ => return Err(ApiError::new(415, "不支持的表格格式")),
    };
    if let Value::Object(map) = &mut doc {
        map.insert("size".to_string(), json!(meta.len()));
        map.insert("mtime".to_string(), json!(crate::fsutil::mtime_ms(&meta)));
    }
    Ok(doc)
}

// ---------------------------------------------------------------- xls (BIFF)

/// Legacy `.xls` is a binary format; calamine reads it so the reader still gets
/// a grid instead of raw text. Styles and formulas are not exposed by calamine
/// for BIFF8, so those cells come through as plain values.
fn read_xls(data: &[u8]) -> ApiResult<Value> {
    use calamine::{open_workbook_auto_from_rs, Data, Reader};
    let cursor = std::io::Cursor::new(data.to_vec());
    let mut book = open_workbook_auto_from_rs(cursor)
        .map_err(|_| ApiError::new(415, "无法读取旧版 Excel 工作簿（.xls）"))?;
    let names = book.sheet_names().to_owned();
    if names.is_empty() {
        return Err(ApiError::new(415, "工作簿里没有工作表"));
    }
    let mut sheets = Vec::new();
    let mut truncated = false;
    for name in names.iter().take(50) {
        let Ok(range) = book.worksheet_range(name) else { continue };
        if range.height() > MAX_ROWS || range.width() > MAX_COLS {
            truncated = true;
        }
        let height = range.height().min(MAX_ROWS);
        let width = range.width().min(MAX_COLS);
        let mut rows = Vec::new();
        let mut used = 0usize;
        for row in 0..height {
            let mut line = Vec::new();
            for col in 0..width {
                if used >= MAX_CELLS {
                    truncated = true;
                    break;
                }
                let cell = range.get((row, col));
                let value = match cell {
                    None | Some(Data::Empty) => Value::Null,
                    Some(Data::String(text)) => {
                        used += 1;
                        json!({ "v": truncate_cell(text) })
                    }
                    Some(Data::Float(number)) => {
                        used += 1;
                        json!({ "v": number.to_string(), "n": true })
                    }
                    Some(Data::Int(number)) => {
                        used += 1;
                        json!({ "v": number.to_string(), "n": true })
                    }
                    Some(Data::Bool(flag)) => {
                        used += 1;
                        json!({ "v": if *flag { "TRUE" } else { "FALSE" } })
                    }
                    Some(other) => {
                        used += 1;
                        json!({ "v": truncate_cell(&other.to_string()) })
                    }
                };
                line.push(value);
            }
            rows.push(Value::Array(line));
        }
        sheets.push(json!({
            "name": name,
            "cols": [],
            "rows": rows,
            "merges": [],
            "freeze": [0, 0],
            "truncated": truncated,
        }));
    }
    Ok(json!({
        "format": "xls",
        "sheets": sheets,
        "warnings": if truncated {
            vec![format!("表格较大，仅显示前 {} 行 / {} 列", MAX_ROWS, MAX_COLS)]
        } else {
            Vec::new()
        },
    }))
}

fn truncate_cell(text: &str) -> String {
    text.chars().take(MAX_CELL_CHARS).collect()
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
    let theme = zip
        .entry("xl/theme/theme1.xml")
        .map(|bytes| parse_theme(&bytes))
        .unwrap_or_default();
    let styles = zip
        .entry("xl/styles.xml")
        .map(|bytes| parse_styles(&bytes, &theme))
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
    let mut grids: Vec<Grid> = Vec::new();
    let mut entries: Vec<String> = Vec::new();
    for (name, rid) in sheets.iter().take(MAX_SHEETS) {
        let Some(target) = rels.get(rid) else { continue };
        let Some(entry) = resolve_entry("xl", target) else { continue };
        let Some(bytes) = zip.entry(&entry) else { continue };
        let mut grid = parse_sheet(&bytes, &shared, &styles, date1904);
        grid.name = name.clone();
        if grid.truncated && !warnings.iter().any(|item| item.contains("行列")) {
            warnings.push(format!("部分工作表超过 {} 行 / {} 列，已截断", MAX_ROWS, MAX_COLS));
        }
        grids.push(grid);
        entries.push(entry);
    }
    let charts = chart_sets(&zip, &entries, &grids);
    for (index, mut grid) in grids.into_iter().enumerate() {
        if let Some(list) = charts.get(index) {
            grid.charts = list.clone();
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

#[derive(Clone, Default)]
struct Xf {
    bold: bool,
    align: Option<&'static str>,
    kind: NumberKind,
    bg: Option<String>,
    fg: Option<String>,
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

fn parse_theme(xml: &[u8]) -> Vec<String> {
    // Styles.xml theme indices follow the "background1, text1, background2,
    // text2, accent1..6" order, which is not the order inside clrScheme.
    const SLOTS: [(&str, usize); 12] = [
        ("dk1", 1),
        ("lt1", 0),
        ("dk2", 3),
        ("lt2", 2),
        ("accent1", 4),
        ("accent2", 5),
        ("accent3", 6),
        ("accent4", 7),
        ("accent5", 8),
        ("accent6", 9),
        ("hlink", 10),
        ("folHlink", 11),
    ];
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut colors = vec![String::new(); 12];
    let mut slot: Option<usize> = None;
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                if let Some((_, index)) = SLOTS.iter().find(|(slot, _)| *slot == name) {
                    slot = Some(*index);
                } else if let Some(index) = slot {
                    if name == "srgbclr" {
                        if let Some(value) = attr(&e, "val") {
                            colors[index] = format!("#{}", value.trim_start_matches('#'));
                        }
                    } else if name == "sysclr" {
                        if let Some(value) = attr(&e, "lastClr") {
                            colors[index] = format!("#{}", value.trim_start_matches('#'));
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                if SLOTS.iter().any(|(slot, _)| *slot == name) {
                    slot = None;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    colors
}

#[derive(Clone, Default)]
struct ColorRef {
    rgb: String,
    theme: Option<usize>,
    tint: f64,
}

impl ColorRef {
    fn of(e: &BytesStart) -> Self {
        Self {
            rgb: attr(e, "rgb").unwrap_or_default(),
            theme: attr(e, "theme").and_then(|value| value.parse::<usize>().ok()),
            tint: attr(e, "tint")
                .and_then(|value| value.parse::<f64>().ok())
                .unwrap_or(0.0),
        }
    }

    fn resolve(&self, theme: &[String]) -> Option<String> {
        let base = if !self.rgb.trim().is_empty() {
            self.rgb.trim().to_string()
        } else {
            theme.get(self.theme?)?.clone()
        };
        let hex = base.trim_start_matches('#');
        // ARGB (8 digits) is common in styles.xml; drop the alpha byte.
        let hex = if hex.len() == 8 { &hex[2..] } else { hex };
        if hex.len() != 6 {
            return None;
        }
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        Some(tinted(r, g, b, self.tint))
    }
}

/// Apply Excel's tint: positive lightens toward white, negative darkens.
fn tinted(r: u8, g: u8, b: u8, tint: f64) -> String {
    let mix = |value: u8| -> u8 {
        let base = value as f64;
        let out = if tint >= 0.0 {
            base + (255.0 - base) * tint
        } else {
            base * (1.0 + tint)
        };
        out.round().clamp(0.0, 255.0) as u8
    };
    format!("#{:02X}{:02X}{:02X}", mix(r), mix(g), mix(b))
}

fn parse_styles(xml: &[u8], theme: &[String]) -> Vec<Xf> {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut fonts: Vec<(bool, Option<String>)> = Vec::new();
    let mut font_bold = false;
    let mut font_color: Option<ColorRef> = None;
    let mut fills: Vec<Option<String>> = Vec::new();
    let mut fill_solid = false;
    let mut fill_color: Option<String> = None;
    let mut xfs: Vec<Xf> = Vec::new();
    let mut current_xf: Option<usize> = None;
    let mut in_fonts = 0usize;
    let mut in_fills = 0usize;
    let mut in_fill = 0usize;
    let mut in_cell_xfs = 0usize;
    let mut custom: HashMap<u32, String> = HashMap::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "fonts" => in_fonts += 1,
                    "font" if in_fonts > 0 => {
                        font_bold = false;
                        font_color = None;
                    }
                    "b" if in_fonts > 0 => font_bold = flag(&e),
                    "color" if in_fonts > 0 => font_color = Some(ColorRef::of(&e)),
                    "fills" => in_fills += 1,
                    "fill" if in_fills > 0 => {
                        in_fill += 1;
                        fill_solid = false;
                        fill_color = None;
                    }
                    "patternFill" if in_fill > 0 => {
                        fill_solid = attr(&e, "patternType").as_deref() == Some("solid");
                    }
                    "fgColor" if in_fill > 0 && fill_solid => {
                        fill_color = ColorRef::of(&e).resolve(theme);
                    }
                    "cellXfs" => in_cell_xfs += 1,
                    "xf" if in_cell_xfs > 0 => {
                        let font_id = attr(&e, "fontId")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        let fill_id = attr(&e, "fillId")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        let num_fmt = attr(&e, "numFmtId")
                            .and_then(|value| value.parse::<u32>().ok())
                            .unwrap_or(0);
                        let (bold, fg) = fonts
                            .get(font_id)
                            .cloned()
                            .unwrap_or((false, None));
                        xfs.push(Xf {
                            bold,
                            align: None,
                            kind: number_kind(num_fmt, custom.get(&num_fmt).map(String::as_str)),
                            bg: fills.get(fill_id).cloned().flatten(),
                            fg,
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
                    "font" if in_fonts > 0 => fonts.push((false, None)),
                    "b" if in_fonts > 0 => font_bold = flag(&e),
                    "color" if in_fonts > 0 => font_color = Some(ColorRef::of(&e)),
                    "fill" if in_fills > 0 => fills.push(None),
                    "patternFill" if in_fill > 0 => {
                        fill_solid = attr(&e, "patternType").as_deref() == Some("solid");
                    }
                    "fgColor" if in_fill > 0 && fill_solid => {
                        fill_color = ColorRef::of(&e).resolve(theme);
                    }
                    "xf" if in_cell_xfs > 0 => {
                        let font_id = attr(&e, "fontId")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        let fill_id = attr(&e, "fillId")
                            .and_then(|value| value.parse::<usize>().ok())
                            .unwrap_or(0);
                        let num_fmt = attr(&e, "numFmtId")
                            .and_then(|value| value.parse::<u32>().ok())
                            .unwrap_or(0);
                        let (bold, fg) = fonts
                            .get(font_id)
                            .cloned()
                            .unwrap_or((false, None));
                        xfs.push(Xf {
                            bold,
                            align: None,
                            kind: number_kind(num_fmt, custom.get(&num_fmt).map(String::as_str)),
                            bg: fills.get(fill_id).cloned().flatten(),
                            fg,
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
                    "font" if in_fonts > 0 => {
                        fonts.push((font_bold, font_color.take().and_then(|c| c.resolve(theme))));
                    }
                    "fills" => in_fills = in_fills.saturating_sub(1),
                    "fill" if in_fill > 0 => {
                        in_fill -= 1;
                        fills.push(fill_color.take());
                    }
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
    freeze: (u32, u32),
    rules: Vec<CfRule>,
    charts: Vec<Value>,
}

/// A conditional-formatting rule reduced to what the reader can paint.
struct CfRule {
    range: (u32, u32, u32, u32),
    kind: CfKind,
}

enum CfKind {
    /// (cfvo type, cfvo value, color) in document order.
    Scale(Vec<(String, Option<f64>, String)>),
    Bar(String),
    /// Icon set: glyph family, icon count, thresholds, reversed order.
    Icons {
        family: &'static str,
        count: u8,
        stops: Vec<(String, Option<f64>)>,
        reverse: bool,
    },
}

struct Cell {
    text: String,
    bold: bool,
    align: Option<&'static str>,
    numeric: bool,
    span: (u32, u32),
    formula: String,
    shared: bool,
    bg: Option<String>,
    fg: Option<String>,
    bar: Option<(f64, String)>,
    icon: Option<(&'static str, u8, u8)>,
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
                        if let Some(bg) = &cell.bg {
                            if bg != "#FFFFFF" {
                                map.insert("bg".to_string(), json!(bg));
                            }
                        }
                        if let Some((part, color)) = &cell.bar {
                            map.insert(
                                "bar".to_string(),
                                json!({ "p": part, "c": color }),
                            );
                        }
                        if let Some(fg) = &cell.fg {
                            if fg != "#000000" {
                                map.insert("fg".to_string(), json!(fg));
                            }
                        }
                        if let Some((family, level, count)) = &cell.icon {
                            map.insert("ic".to_string(), json!([family, level, count]));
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
        let mut value = json!({
            "name": self.name,
            "cols": self.cols,
            "rows": rows,
            "merges": merges,
            "freeze": [self.freeze.0, self.freeze.1],
            "truncated": self.truncated,
        });
        if !self.charts.is_empty() {
            value
                .as_object_mut()
                .expect("sheet is an object")
                .insert("charts".to_string(), json!(self.charts));
        }
        value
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
        freeze: (0, 0),
        rules: Vec::new(),
        charts: Vec::new(),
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
    let mut shared_masters: HashMap<String, (String, u32, u32)> = HashMap::new();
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
                        let xf = styles.get(style_index).cloned().unwrap_or_default();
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
                                shared_masters.insert(
                                    formula_si.clone(),
                                    (formula.clone(), row_index, col_index),
                                );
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
                                bg: xf.bg.clone(),
                                fg: xf.fg.clone(),
                                bar: None,
                                icon: None,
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
    // and shift its relative references by the row/column offset.
    for (key, si) in shared_pending {
        if let Some((formula, master_row, master_col)) = shared_masters.get(&si) {
            let shifted = shift_formula(
                formula,
                key.0 as i64 - *master_row as i64,
                key.1 as i64 - *master_col as i64,
            );
            if let Some(cell) = grid.cells.get_mut(&key) {
                cell.formula = shifted;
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
    parse_views_and_rules(xml, &mut grid);
    apply_rules(&mut grid);
    grid
}

/// Sheet views (freeze panes) and conditional formatting live alongside the
/// cells; they only need a light scan, not the full cell state machine.
fn parse_views_and_rules(xml: &[u8], grid: &mut Grid) {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut buf = Vec::new();
    let mut range: Option<(u32, u32, u32, u32)> = None;
    let mut kind = String::new();
    let mut stops: Vec<(String, Option<f64>)> = Vec::new();
    let mut colors: Vec<String> = Vec::new();
    let mut icon_style = String::new();
    let mut icon_reverse = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                match name.as_str() {
                    "pane" => set_freeze(grid, &e),
                    "conditionalformatting" => {
                        range = attr(&e, "sqref").and_then(|sqref| {
                            let first = sqref.split_whitespace().next()?;
                            let (a, b) = first.split_once(':').unwrap_or((first, first));
                            let (r1, c1) = parse_ref(a)?;
                            let (r2, c2) = parse_ref(b)?;
                            Some((r1, c1, r2, c2))
                        });
                        kind.clear();
                        stops.clear();
                        colors.clear();
                    }
                    "cfrule" if range.is_some() => {
                        kind = attr(&e, "type").unwrap_or_default();
                        stops.clear();
                        colors.clear();
                        icon_style.clear();
                        icon_reverse = false;
                    }
                    "iconset" if range.is_some() => {
                        icon_style = attr(&e, "iconSet").unwrap_or_else(|| "3TrafficLights1".to_string());
                        icon_reverse = matches!(attr(&e, "reverse").as_deref(), Some("1") | Some("true"));
                    }
                    "cfvo" if range.is_some() => {
                        stops.push((
                            attr(&e, "type").unwrap_or_else(|| "min".to_string()),
                            attr(&e, "val").and_then(|value| value.parse::<f64>().ok()),
                        ));
                    }
                    "color" if range.is_some() => {
                        if let Some(rgb) = attr(&e, "rgb") {
                            colors.push(rgb_color(&rgb));
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                if name == "cfrule" {
                    if let Some(range) = range {
                        match kind.as_str() {
                            "colorScale" if colors.len() >= 2 => {
                                let stops: Vec<(String, Option<f64>, String)> = stops
                                    .iter()
                                    .cloned()
                                    .zip(colors.iter().cloned())
                                    .map(|((kind, value), color)| (kind, value, color))
                                    .collect();
                                grid.rules.push(CfRule {
                                    range,
                                    kind: CfKind::Scale(stops),
                                });
                            }
                            "dataBar" if !colors.is_empty() => {
                                grid.rules.push(CfRule {
                                    range,
                                    kind: CfKind::Bar(colors[0].clone()),
                                });
                            }
                            "iconSet" if !stops.is_empty() => {
                                grid.rules.push(CfRule {
                                    range,
                                    kind: CfKind::Icons {
                                        family: icon_family(&icon_style),
                                        count: stops.len().clamp(2, 5) as u8,
                                        stops: stops.clone(),
                                        reverse: icon_reverse,
                                    },
                                });
                            }
                            _ => {}
                        }
                    }
                    range = None;
                    kind.clear();
                } else if name == "conditionalformatting" {
                    range = None;
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}

fn set_freeze(grid: &mut Grid, e: &BytesStart) {
    let state = attr(e, "state").unwrap_or_default();
    if state != "frozen" && state != "frozenSplit" {
        return;
    }
    if let Some((row, col)) = attr(e, "topLeftCell").and_then(|cell| parse_ref(&cell)) {
        grid.freeze = (row.saturating_sub(1), col.saturating_sub(1));
        return;
    }
    let rows = attr(e, "ySplit")
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0)
        .ceil() as u32;
    let cols = attr(e, "xSplit")
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(0.0)
        .ceil() as u32;
    grid.freeze = (rows, cols);
}

fn icon_family(style: &str) -> &'static str {
    let lower = style.to_ascii_lowercase();
    if lower.contains("arrow") {
        "arrow"
    } else if lower.contains("flag") {
        "flag"
    } else if lower.contains("sign") {
        "sign"
    } else if lower.contains("symbol") {
        "symbol"
    } else if lower.contains("rating") || lower.contains("redtoblack") {
        "rating"
    } else if lower.contains("quarter") {
        "quarter"
    } else {
        "traffic"
    }
}

fn rgb_color(rgb: &str) -> String {
    let hex = rgb.trim_start_matches('#');
    let hex = if hex.len() == 8 { &hex[2..] } else { hex };
    format!("#{}", hex.to_ascii_uppercase())
}

/// Paint color scales and data bars; both need the numeric range of the rule.
fn apply_rules(grid: &mut Grid) {
    for rule in std::mem::take(&mut grid.rules) {
        let (r1, c1, r2, c2) = rule.range;
        let values: Vec<f64> = (r1..=r2)
            .flat_map(|row| (c1..=c2).map(move |col| (row, col)))
            .filter_map(|key| {
                grid.cells
                    .get(&key)
                    .and_then(|cell| cell.text.replace(',', "").trim().parse::<f64>().ok())
            })
            .collect();
        if values.is_empty() {
            continue;
        }
        let low = values.iter().cloned().fold(f64::INFINITY, f64::min);
        let high = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        if !low.is_finite() || !high.is_finite() {
            continue;
        }
        match &rule.kind {
            CfKind::Bar(color) => {
                for &(row, col) in grid.cells.keys().copied().collect::<Vec<_>>().iter() {
                    if row < r1 || row > r2 || col < c1 || col > c2 {
                        continue;
                    }
                    let Some(cell) = grid.cells.get_mut(&(row, col)) else { continue };
                    let Ok(value) = cell.text.replace(',', "").trim().parse::<f64>() else { continue };
                    let part = if high > low { (value - low) / (high - low) } else { 1.0 };
                    cell.bar = Some((part.clamp(0.0, 1.0), color.clone()));
                }
            }
            CfKind::Scale(stops) => {
                let points: Vec<(f64, String)> = stops
                    .iter()
                    .map(|(kind, value, color)| {
                        let at = match kind.as_str() {
                            "min" => low,
                            "max" => high,
                            "num" => value.unwrap_or(low),
                            _ => quantile(&values, value.unwrap_or(50.0)),
                        };
                        (at, color.clone())
                    })
                    .collect();
                for &(row, col) in grid.cells.keys().copied().collect::<Vec<_>>().iter() {
                    if row < r1 || row > r2 || col < c1 || col > c2 {
                        continue;
                    }
                    let Some(cell) = grid.cells.get_mut(&(row, col)) else { continue };
                    let Ok(value) = cell.text.replace(',', "").trim().parse::<f64>() else { continue };
                    cell.bg = Some(scale_color(&points, value));
                }
            }
            CfKind::Icons {
                family,
                count,
                stops,
                reverse,
            } => {
                let points: Vec<f64> = stops
                    .iter()
                    .map(|(kind, value)| match kind.as_str() {
                        "min" => low,
                        "max" => high,
                        "num" => value.unwrap_or(low),
                        _ => quantile(&values, value.unwrap_or(0.0)),
                    })
                    .collect();
                for &(row, col) in grid.cells.keys().copied().collect::<Vec<_>>().iter() {
                    if row < r1 || row > r2 || col < c1 || col > c2 {
                        continue;
                    }
                    let Some(cell) = grid.cells.get_mut(&(row, col)) else { continue };
                    let Ok(value) = cell.text.replace(',', "").trim().parse::<f64>() else { continue };
                    let mut level = 0usize;
                    for (index, at) in points.iter().enumerate() {
                        if value >= *at {
                            level = index;
                        }
                    }
                    let last = (*count as usize).saturating_sub(1);
                    let mut level = level.min(last);
                    if *reverse {
                        level = last - level;
                    }
                    cell.icon = Some((*family, level as u8, *count));
                }
            }
        }
    }
}

fn quantile(values: &[f64], percent: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = ((percent.clamp(0.0, 100.0) / 100.0) * (sorted.len() as f64 - 1.0)).round();
    sorted[index as usize]
}

fn scale_color(stops: &[(f64, String)], value: f64) -> String {
    let mut points = stops.to_vec();
    points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let first = &points[0];
    let last = &points[points.len() - 1];
    if value <= first.0 {
        return first.1.clone();
    }
    if value >= last.0 {
        return last.1.clone();
    }
    for pair in points.windows(2) {
        let (low, high) = (&pair[0], &pair[1]);
        if value >= low.0 && value <= high.0 {
            let span = (high.0 - low.0).max(f64::EPSILON);
            return blend(&low.1, &high.1, (value - low.0) / span);
        }
    }
    last.1.clone()
}

fn blend(from: &str, to: &str, t: f64) -> String {
    let parse = |hex: &str| -> Option<(f64, f64, f64)> {
        let hex = hex.trim_start_matches('#');
        if hex.len() != 6 {
            return None;
        }
        Some((
            u8::from_str_radix(&hex[0..2], 16).ok()? as f64,
            u8::from_str_radix(&hex[2..4], 16).ok()? as f64,
            u8::from_str_radix(&hex[4..6], 16).ok()? as f64,
        ))
    };
    let (Some(a), Some(b)) = (parse(from), parse(to)) else {
        return from.to_string();
    };
    let mix = |x: f64, y: f64| (x + (y - x) * t).round().clamp(0.0, 255.0) as u8;
    format!("#{:02X}{:02X}{:02X}", mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// Shift the relative A1 references in a shared formula by (row, column).
fn shift_formula(formula: &str, dr: i64, dc: i64) -> String {
    if dr == 0 && dc == 0 {
        return formula.to_string();
    }
    static REF: OnceLock<Regex> = OnceLock::new();
    let re = REF.get_or_init(|| {
        Regex::new(r#"(^|[^A-Za-z0-9_])(\$?)([A-Za-z]{1,3})(\$?)([0-9]{1,7})"#).unwrap()
    });
    let mut out = String::with_capacity(formula.len() + 16);
    let mut last = 0usize;
    for caps in re.captures_iter(formula) {
        let whole = caps.get(0).unwrap();
        let quotes = formula[..whole.start()].matches('"').count();
        if quotes % 2 == 1 {
            continue;
        }
        if formula[whole.end()..].starts_with('(') {
            continue;
        }
        let col_abs = caps.get(2).map(|m| !m.as_str().is_empty()).unwrap_or(false);
        let row_abs = caps.get(4).map(|m| !m.as_str().is_empty()).unwrap_or(false);
        let col_text = caps.get(3).unwrap().as_str().to_ascii_uppercase();
        let row_text = caps.get(5).unwrap().as_str();
        let mut col = col_text
            .chars()
            .fold(0i64, |acc, ch| acc * 26 + (ch as i64 - 64));
        let mut row: i64 = row_text.parse().unwrap_or(0);
        if row == 0 {
            continue;
        }
        if !col_abs {
            col += dc;
        }
        if !row_abs {
            row += dr;
        }
        if col < 1 || col > 16384 || row < 1 || row > 1_048_576 {
            continue;
        }
        out.push_str(&formula[last..whole.start()]);
        out.push_str(caps.get(1).unwrap().as_str());
        if col_abs {
            out.push('$');
        }
        out.push_str(&index_to_col(col));
        if row_abs {
            out.push('$');
        }
        out.push_str(&row.to_string());
        last = whole.end();
    }
    out.push_str(&formula[last..]);
    out
}

fn index_to_col(mut index: i64) -> String {
    let mut chars = Vec::new();
    while index > 0 {
        chars.push((b'A' + ((index - 1) % 26) as u8) as char);
        index = (index - 1) / 26;
    }
    chars.iter().rev().collect()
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

// ---------------------------------------------------------------- charts

const MAX_CHARTS: usize = 6;
const MAX_SERIES: usize = 12;
const MAX_POINTS: usize = 60;

#[derive(Default)]
struct ChartSeries {
    name: String,
    cats_ref: String,
    vals_ref: String,
    cats: Vec<String>,
    vals: Vec<f64>,
    values: Vec<f64>,
}

impl ChartSeries {
    fn resolve(&mut self, grids: &HashMap<&str, &Grid>) {
        if self.values.is_empty() {
            if let Some((values, cats)) = resolve_range(grids, &self.vals_ref, &self.cats_ref) {
                self.values = values;
                if self.cats.is_empty() {
                    self.cats = cats;
                }
            }
        }
        if self.name.contains('!') {
            if let Some(label) = first_cell_text(grids, &self.name) {
                self.name = label;
            }
        }
        self.values.truncate(MAX_POINTS);
        self.cats.truncate(MAX_POINTS);
    }
}

/// Charts live in drawings anchored on a worksheet. Each entry in the result
/// corresponds to the sheet at the same index.
fn chart_sets(zip: &Zip, entries: &[String], grids: &[Grid]) -> Vec<Vec<Value>> {
    let mut by_name: HashMap<&str, &Grid> = HashMap::new();
    for grid in grids {
        by_name.insert(grid.name.as_str(), grid);
    }
    let mut out = Vec::new();
    for entry in entries {
        let mut list = Vec::new();
        for (chart_path, anchor) in drawing_charts(zip, entry) {
            let Some(bytes) = zip.entry(&chart_path) else { continue };
            if let Some(chart) = parse_chart(&bytes, &by_name, &anchor) {
                list.push(chart);
            }
            if list.len() >= MAX_CHARTS {
                break;
            }
        }
        out.push(list);
    }
    out
}

fn drawing_charts(zip: &Zip, sheet_entry: &str) -> Vec<(String, String)> {
    let rel_entry = format!(
        "xl/worksheets/_rels/{}.rels",
        sheet_entry.rsplit('/').next().unwrap_or("sheet.xml")
    );
    let Some(rels_bytes) = zip.entry(&rel_entry) else { return Vec::new() };
    let rels = pack::relationships(&rels_bytes);
    let Some(drawing_path) = rels
        .values()
        .find(|target| target.contains("drawing"))
        .and_then(|target| resolve_entry("xl/worksheets", target))
    else {
        return Vec::new();
    };
    let Some(drawing) = zip.entry(&drawing_path) else { return Vec::new() };
    let drawing_rels = {
        let rel = format!(
            "xl/drawings/_rels/{}.rels",
            drawing_path.rsplit('/').next().unwrap_or("drawing.xml")
        );
        zip.entry(&rel)
            .map(|bytes| pack::relationships(&bytes))
            .unwrap_or_default()
    };

    let text = String::from_utf8_lossy(&drawing);
    let mut reader = Reader::from_str(&text);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut in_from = false;
    let mut from = (0u32, 0u32);
    let mut from_tag = String::new();
    let mut rid = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "from" => {
                        in_from = true;
                        from = (0, 0);
                    }
                    "chart" => rid = attr_q(&e, "r:id").unwrap_or_default(),
                    "col" | "row" if in_from => from_tag = name,
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "chart" {
                    rid = attr_q(&e, "r:id").unwrap_or_default();
                }
            }
            Ok(Event::Text(e)) => {
                if in_from && !from_tag.is_empty() {
                    let value = e.xml_content(XmlVersion::Implicit1_0);
                    if let Ok(index) = value.trim().parse::<u32>() {
                        if from_tag == "col" {
                            from.0 = index;
                        } else {
                            from.1 = index;
                        }
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().as_ref().to_string();
                if name == "from" {
                    in_from = false;
                    from_tag.clear();
                } else if matches!(name.as_str(), "col" | "row") {
                    from_tag.clear();
                } else if matches!(
                    name.as_str(),
                    "twoCellAnchor" | "oneCellAnchor" | "absoluteAnchor"
                ) {
                    if !rid.is_empty() {
                        if let Some(target) = drawing_rels.get(&rid) {
                            if let Some(path) = resolve_entry("xl/drawings", target) {
                                out.push((path, cell_name(from.1, from.0)));
                            }
                        }
                    }
                    rid.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

fn cell_name(row: u32, col: u32) -> String {
    format!("{}{}", index_to_col(col as i64 + 1), row + 1)
}

fn parse_chart(xml: &[u8], grids: &HashMap<&str, &Grid>, anchor: &str) -> Option<Value> {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut buf = Vec::new();
    let mut kind = String::new();
    let mut title = String::new();
    let mut title_done = false;
    let mut in_title = false;
    let mut this_series: Vec<Value> = Vec::new();
    let mut cur: Option<ChartSeries> = None;
    let mut field = String::new();
    let mut in_f = false;
    let mut f_text = String::new();
    let mut in_v = false;
    let mut v_text = String::new();
    let mut in_pt = false;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "barChart" => {
                        kind = if attr(&e, "val").as_deref() == Some("bar") {
                            "bar".to_string()
                        } else {
                            "col".to_string()
                        }
                    }
                    "lineChart" => kind = "line".to_string(),
                    "pieChart" | "doughnutChart" => kind = "pie".to_string(),
                    "areaChart" => kind = "area".to_string(),
                    "title" if !title_done => in_title = true,
                    "ser" => cur = Some(ChartSeries::default()),
                    "tx" | "cat" | "val" if cur.is_some() => field = name.clone(),
                    "f" => {
                        in_f = true;
                        f_text.clear();
                    }
                    "pt" => in_pt = true,
                    "v" => {
                        in_v = true;
                        v_text.clear();
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                // `<c:barDir val="bar"/>` is self-closing in most writers.
                if e.local_name().as_ref() == "barDir" {
                    kind = if attr(&e, "val").as_deref() == Some("bar") {
                        "bar".to_string()
                    } else {
                        "col".to_string()
                    };
                }
            }
            Ok(Event::Text(e)) => {
                if in_f {
                    f_text.push_str(&e.xml_content(XmlVersion::Implicit1_0));
                } else if in_v {
                    v_text.push_str(&e.xml_content(XmlVersion::Implicit1_0));
                } else if in_title {
                    let chunk = e.xml_content(XmlVersion::Implicit1_0);
                    if !chunk.trim().is_empty() {
                        title.push_str(chunk.trim());
                    }
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "f" => {
                        in_f = false;
                        if let Some(series) = cur.as_mut() {
                            match field.as_str() {
                                "tx" => series.name = f_text.trim().to_string(),
                                "cat" => series.cats_ref = f_text.trim().to_string(),
                                "val" => series.vals_ref = f_text.trim().to_string(),
                                _ => {}
                            }
                        }
                    }
                    "v" => {
                        in_v = false;
                        if in_pt {
                            if let Some(series) = cur.as_mut() {
                                match field.as_str() {
                                    "cat" => series.cats.push(v_text.trim().to_string()),
                                    "val" => series
                                        .vals
                                        .push(v_text.trim().parse::<f64>().unwrap_or(f64::NAN)),
                                    "tx" if series.name.is_empty() => {
                                        series.name = v_text.trim().to_string()
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    "pt" => in_pt = false,
                    "ser" => {
                        if let Some(mut series) = cur.take() {
                            series.resolve(grids);
                            if !series.values.is_empty() && this_series.len() < MAX_SERIES {
                                this_series.push(json!({
                                    "name": series.name,
                                    "cats": series.cats,
                                    "vals": series.values,
                                }));
                            }
                        }
                    }
                    "title" => {
                        in_title = false;
                        if !title.trim().is_empty() {
                            title_done = true;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    if kind.is_empty() || this_series.is_empty() {
        return None;
    }
    // Row-wise pie data arrives as one single-value series per cell; fold them
    // back into a single set of slices.
    if kind == "pie" && this_series.len() > 1 {
        let single = this_series
            .iter()
            .all(|serie| serie["vals"].as_array().map(Vec::len) == Some(1));
        if single {
            let labels: Vec<String> = this_series[0]["cats"]
                .as_array()
                .map(|cats| {
                    cats.iter()
                        .filter_map(|cat| cat.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let mut vals = Vec::new();
            for serie in this_series.iter() {
                if let Some(value) = serie["vals"].as_array().and_then(|v| v.first()) {
                    vals.push(value.clone());
                }
            }
            let mut cats = Vec::new();
            for index in 0..vals.len() {
                cats.push(
                    labels
                        .get(index)
                        .cloned()
                        .or_else(|| {
                            this_series[index]["cats"]
                                .as_array()
                                .and_then(|c| c.first())
                                .and_then(|c| c.as_str())
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| format!("第 {} 项", index + 1)),
                );
            }
            this_series = vec![json!({ "name": "", "cats": cats, "vals": vals })];
        }
    }
    Some(json!({
        "kind": kind,
        "title": title,
        "anchor": anchor,
        "series": this_series,
    }))
}

/// Turn `'Sheet 1'!$B$2:$B$9` into numbers and category labels.
fn resolve_range(
    grids: &HashMap<&str, &Grid>,
    vals_ref: &str,
    cats_ref: &str,
) -> Option<(Vec<f64>, Vec<String>)> {
    let (sheet, r1, c1, r2, c2) = split_range(vals_ref)?;
    let grid = grids.get(sheet.as_str())?;
    let mut values = Vec::new();
    for row in r1..=r2 {
        for col in c1..=c2 {
            let value = grid
                .cells
                .get(&(row, col))
                .and_then(|cell| cell.text.replace(',', "").trim().parse::<f64>().ok())
                .unwrap_or(f64::NAN);
            values.push(value);
            if values.len() >= MAX_POINTS {
                break;
            }
        }
    }
    let mut cats = Vec::new();
    if let Some((sheet, a, b, c, d)) = split_range(cats_ref) {
        if let Some(cat_grid) = grids.get(sheet.as_str()) {
            for row in a..=c {
                for col in b..=d {
                    if let Some(cell) = cat_grid.cells.get(&(row, col)) {
                        cats.push(cell.text.clone());
                    }
                    if cats.len() >= MAX_POINTS {
                        break;
                    }
                }
            }
        }
    }
    Some((values, cats))
}

fn first_cell_text(grids: &HashMap<&str, &Grid>, reference: &str) -> Option<String> {
    let (sheet, r1, c1, _, _) = split_range(reference)?;
    let grid = grids.get(sheet.as_str())?;
    grid.cells
        .get(&(r1, c1))
        .map(|cell| cell.text.clone())
        .filter(|text| !text.trim().is_empty())
}

fn split_range(reference: &str) -> Option<(String, u32, u32, u32, u32)> {    let (sheet, cells) = reference.rsplit_once('!')?;
    let sheet = sheet.trim().trim_matches('\'').replace("''", "'");
    let (start, end) = cells.split_once(':').unwrap_or((cells, cells));
    let start = start.replace('$', "");
    let end = end.replace('$', "");
    let (r1, c1) = parse_ref(&start)?;
    let (r2, c2) = parse_ref(&end)?;
    Some((sheet, r1, c1, r2, c2))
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
