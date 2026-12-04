//! Read-only parsing for Word documents.
//!
//! `.docx` / `.docm` are OOXML packages: a zip archive whose
//! `word/document.xml` describes paragraphs, runs, tables and pictures.
//! `.doc` is the Word 97-2003 binary format: a compound file whose
//! `WordDocument` stream is cut into pieces by a table in `0Table` / `1Table`.
//!
//! Both formats are turned into the same block list, which the webview renders
//! as a paper-like page. PDFs never reach this module: the viewer hands the
//! bytes to pdf.js so the real page layout is preserved.

use crate::error::{ApiError, ApiResult};
use crate::pack::{
    attr, base64, image_mime, le_u16, le_u32, Zip, MAX_BYTES, MAX_IMAGE, MAX_TEXT,
};
use encoding_rs::GBK;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

const MAX_BLOCKS: usize = 20_000;
const MAX_IMAGES_TOTAL: usize = 16 * 1024 * 1024;
const EMU_PER_PX: f64 = 9525.0;

/// Parse `path` into `{ format, blocks, warnings, ... }`.
pub fn open(path: &Path) -> ApiResult<Value> {
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        return Err(ApiError::bad_request("这是一个文件夹"));
    }
    if meta.len() > MAX_BYTES {
        return Err(ApiError::new(413, "文档超过 64MB，无法预览"));
    }
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let data = std::fs::read(path)?;
    // Sniff the container instead of trusting the extension: a .doc that is
    // really OOXML (or the other way round) still opens.
    let mut doc = if data.starts_with(b"PK\x03\x04") {
        read_docx(&data)?
    } else if data.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        // Word 97-2003 layout lives in binary structures; when a local Word is
        // available we let it convert to OOXML once, then read that instead.
        match converted_docx(path) {
            Some(bytes) => {
                let mut value = read_docx(&bytes)?;
                if let Value::Object(map) = &mut value {
                    map.insert("format".to_string(), json!("doc"));
                    map.insert(
                        "warnings".to_string(),
                        json!(["旧版 .doc 已由本机 Word 转换为 OOXML 后预览"]),
                    );
                }
                value
            }
            None => read_doc(&data)?,
        }
    } else if matches!(ext.as_str(), "doc" | "docx" | "docm") {
        return Err(ApiError::new(415, "文档内容无法识别，可能已损坏"));
    } else {
        return Err(ApiError::new(415, "不支持的文档格式"));
    };
    if let Value::Object(map) = &mut doc {
        map.insert("size".to_string(), json!(meta.len()));
        map.insert("mtime".to_string(), json!(crate::fsutil::mtime_ms(&meta)));
    }
    Ok(doc)
}

// ---------------------------------------------------------------- docx (OOXML)

fn read_docx(data: &[u8]) -> ApiResult<Value> {
    let zip = Zip::new(data);
    let document = zip
        .entry("word/document.xml")
        .ok_or_else(|| ApiError::new(415, "无法读取文档正文（不是有效的 .docx）"))?;
    let rels = zip
        .entry("word/_rels/document.xml.rels")
        .map(|bytes| parse_rels(&bytes))
        .unwrap_or_default();
    let styles = zip
        .entry("word/styles.xml")
        .map(|bytes| parse_styles(&bytes))
        .unwrap_or_default();

    let xml = String::from_utf8_lossy(&document);
    let mut parser = DocxParser::new(zip, rels, styles);
    parser.run(&xml);

    Ok(json!({
        "format": "docx",
        "blocks": parser.blocks,
        "warnings": parser.warnings,
    }))
}

struct DocxParser<'a> {
    zip: Zip<'a>,
    rels: HashMap<String, Rel>,
    styles: HashMap<String, String>,
    blocks: Vec<Value>,
    warnings: Vec<String>,
    text_len: usize,
    image_bytes: usize,

    // paragraph
    p_depth: usize,
    para_kind: String,
    para_level: u8,
    para_runs: Vec<Value>,
    para_style: String,
    para_list: bool,
    para_outline: Option<u8>,
    para_align: String,

    // run
    in_run: bool,
    run_text: String,
    run_bold: bool,
    run_italic: bool,
    run_underline: bool,
    run_strike: bool,
    run_code: bool,
    run_href: Option<String>,

    // flags
    in_text: bool,
    in_rpr: bool,
    in_ppr: bool,
    in_num: bool,
    skip_depth: usize,

    // table
    tbl_depth: usize,
    in_tr: bool,
    in_tc: bool,
    tbl_rows: Vec<Value>,
    tbl_row: Vec<String>,
    tbl_header: bool,
    tbl_cell: String,

    // drawing
    in_drawing: bool,
    blip: Option<String>,
    extent: (u64, u64),
    hyperlink: Option<String>,
}

struct Rel {
    target: String,
    external: bool,
}

impl<'a> DocxParser<'a> {
    fn new(
        zip: Zip<'a>,
        rels: HashMap<String, Rel>,
        styles: HashMap<String, String>,
    ) -> Self {
        Self {
            zip,
            rels,
            styles,
            blocks: Vec::new(),
            warnings: Vec::new(),
            text_len: 0,
            image_bytes: 0,
            p_depth: 0,
            para_kind: "p".to_string(),
            para_level: 0,
            para_runs: Vec::new(),
            para_style: String::new(),
            para_list: false,
            para_outline: None,
            para_align: String::new(),
            in_run: false,
            run_text: String::new(),
            run_bold: false,
            run_italic: false,
            run_underline: false,
            run_strike: false,
            run_code: false,
            run_href: None,
            in_text: false,
            in_rpr: false,
            in_ppr: false,
            in_num: false,
            skip_depth: 0,
            tbl_depth: 0,
            in_tr: false,
            in_tc: false,
            tbl_rows: Vec::new(),
            tbl_row: Vec::new(),
            tbl_header: false,
            tbl_cell: String::new(),
            in_drawing: false,
            blip: None,
            extent: (0, 0),
            hyperlink: None,
        }
    }

    fn run(&mut self, xml: &str) {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    let name = e.local_name().as_ref().to_string();
                    self.start(&name, &e);
                }
                Ok(Event::Empty(e)) => {
                    let name = e.local_name().as_ref().to_string();
                    self.start(&name, &e);
                    self.end(&name);
                }
                Ok(Event::End(e)) => {
                    let name = e.local_name().as_ref().to_string();
                    self.end(&name);
                }
                Ok(Event::Text(e)) => {
                    if self.in_text && self.skip_depth == 0 {
                        let text = e.xml_content(XmlVersion::Implicit1_0);
                        self.push_text(&text);
                    }
                }
                Ok(Event::CData(e)) => {
                    if self.in_text && self.skip_depth == 0 {
                        let text = e.xml_content(XmlVersion::Implicit1_0);
                        self.push_text(&text);
                    }
                }
                Ok(Event::GeneralRef(e)) => {
                    if self.in_text && self.skip_depth == 0 {
                        let mut text = String::new();
                        crate::pack::push_ref(&mut text, &e);
                        self.push_text(&text);
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => {
                    self.warnings.push("文档正文包含无法解析的内容，已尽量展示可读部分".to_string());
                    break;
                }
                _ => {}
            }
            buf.clear();
        }
        // A truncated document may end mid-paragraph.
        if self.p_depth > 0 {
            self.p_depth = 0;
            self.finish_para();
        }
    }

    fn start(&mut self, name: &str, e: &BytesStart) {
        match name {
            "p" => {
                self.p_depth += 1;
                if self.p_depth == 1 {
                    self.para_kind = "p".to_string();
                    self.para_level = 0;
                    self.para_runs.clear();
                    self.para_style.clear();
                    self.para_list = false;
                    self.para_outline = None;
                    self.para_align.clear();
                }
            }
            "pPr" => self.in_ppr = true,
            "pStyle" => {
                if self.in_ppr {
                    self.para_style = attr(e, "val").unwrap_or_default();
                }
            }
            "numPr" => {
                if self.in_ppr {
                    self.para_list = true;
                    self.in_num = true;
                }
            }
            "ilvl" => {
                if self.in_num {
                    self.para_level = attr(e, "val")
                        .and_then(|value| value.parse::<u8>().ok())
                        .unwrap_or(0)
                        .min(8);
                }
            }
            "outlineLvl" => {
                if self.in_ppr {
                    self.para_outline = attr(e, "val").and_then(|value| value.parse::<u8>().ok());
                }
            }
            "jc" => {
                if self.in_ppr {
                    self.para_align = attr(e, "val").unwrap_or_default();
                }
            }
            "r" => {
                self.in_run = true;
                self.run_text.clear();
                self.run_bold = false;
                self.run_italic = false;
                self.run_underline = false;
                self.run_strike = false;
                self.run_code = false;
                self.run_href = self.hyperlink.clone();
            }
            "rPr" => self.in_rpr = true,
            "b" | "bCs" => {
                if self.in_rpr {
                    self.run_bold = flag(e);
                }
            }
            "i" | "iCs" => {
                if self.in_rpr {
                    self.run_italic = flag(e);
                }
            }
            "u" => {
                if self.in_rpr {
                    let value = attr(e, "val").unwrap_or_default();
                    self.run_underline = !matches!(value.as_str(), "none" | "0" | "false");
                }
            }
            "strike" | "dstrike" => {
                if self.in_rpr {
                    self.run_strike = flag(e);
                }
            }
            "rStyle" => {
                if self.in_rpr {
                    let value = attr(e, "val").unwrap_or_default().to_ascii_lowercase();
                    if value.contains("code") {
                        self.run_code = true;
                    }
                }
            }
            "t" => self.in_text = true,
            "tab" => self.push_text("\t"),
            "br" | "cr" => self.push_text("\n"),
            "noBreakHyphen" => self.push_text("-"),
            "del" => self.skip_depth += 1,
            "instrText" => self.skip_depth += 1,
            "hyperlink" => {
                let rid = attr(e, "id").unwrap_or_default();
                self.hyperlink = self
                    .rels
                    .get(&rid)
                    .filter(|rel| rel.external)
                    .map(|rel| rel.target.clone());
            }
            "tbl" => {
                self.tbl_depth += 1;
                if self.tbl_depth == 1 {
                    self.tbl_rows.clear();
                }
            }
            "tr" => {
                if self.tbl_depth == 1 {
                    self.in_tr = true;
                    self.tbl_row.clear();
                    self.tbl_header = false;
                }
            }
            "tblHeader" => {
                if self.in_tr {
                    self.tbl_header = flag(e);
                }
            }
            "tc" => {
                if self.tbl_depth == 1 {
                    self.in_tc = true;
                    self.tbl_cell.clear();
                }
            }
            "drawing" | "pict" => {
                self.in_drawing = true;
                self.blip = None;
                self.extent = (0, 0);
            }
            "blip" | "imagedata" => {
                if self.in_drawing {
                    self.blip = attr(e, "embed").or_else(|| attr(e, "id"));
                }
            }
            "extent" => {
                if self.in_drawing {
                    self.extent = (
                        attr(e, "cx").and_then(|v| v.parse().ok()).unwrap_or(0),
                        attr(e, "cy").and_then(|v| v.parse().ok()).unwrap_or(0),
                    );
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, name: &str) {
        match name {
            "p" => {
                if self.p_depth == 1 {
                    self.finish_para();
                }
                self.p_depth = self.p_depth.saturating_sub(1);
            }
            "pPr" => self.in_ppr = false,
            "numPr" => self.in_num = false,
            "r" => self.finish_run(),
            "rPr" => self.in_rpr = false,
            "t" => self.in_text = false,
            "del" | "instrText" => self.skip_depth = self.skip_depth.saturating_sub(1),
            "hyperlink" => self.hyperlink = None,
            "tc" => {
                if self.tbl_depth == 1 {
                    self.in_tc = false;
                    self.tbl_row.push(self.tbl_cell.trim().to_string());
                    self.tbl_cell.clear();
                }
            }
            "tr" => {
                if self.tbl_depth == 1 {
                    self.in_tr = false;
                    self.tbl_rows.push(json!({
                        "header": self.tbl_header,
                        "cells": std::mem::take(&mut self.tbl_row),
                    }));
                }
            }
            "tbl" => {
                if self.tbl_depth == 1 && !self.tbl_rows.is_empty() {
                    let rows = std::mem::take(&mut self.tbl_rows);
                    self.push_block(json!({ "t": "table", "rows": rows }));
                }
                self.tbl_depth = self.tbl_depth.saturating_sub(1);
            }
            "drawing" | "pict" => {
                if self.in_drawing {
                    self.in_drawing = false;
                    if let Some(rid) = self.blip.take() {
                        self.push_image(&rid);
                    }
                }
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if self.text_len >= MAX_TEXT {
            return;
        }
        self.text_len += text.len();
        if self.in_run {
            self.run_text.push_str(text);
        } else if self.p_depth > 0 {
            // Text outside a run still belongs to the paragraph.
            self.run_text.push_str(text);
        }
    }

    fn finish_run(&mut self) {
        if !self.in_run {
            return;
        }
        self.in_run = false;
        if self.run_text.is_empty() {
            return;
        }
        let mut run = json!({ "text": std::mem::take(&mut self.run_text) });
        let map = run.as_object_mut().expect("run is an object");
        if self.run_bold {
            map.insert("bold".to_string(), json!(true));
        }
        if self.run_italic {
            map.insert("italic".to_string(), json!(true));
        }
        if self.run_underline {
            map.insert("underline".to_string(), json!(true));
        }
        if self.run_strike {
            map.insert("strike".to_string(), json!(true));
        }
        if self.run_code {
            map.insert("code".to_string(), json!(true));
        }
        if let Some(href) = &self.run_href {
            map.insert("href".to_string(), json!(href));
        }
        self.para_runs.push(run);
    }

    fn finish_para(&mut self) {
        self.finish_run();
        let runs = std::mem::take(&mut self.para_runs);
        let text_len: usize = runs
            .iter()
            .filter_map(|run| run.get("text").and_then(Value::as_str))
            .map(str::len)
            .sum();

        if self.in_tc {
            if !runs.is_empty() {
                if !self.tbl_cell.is_empty() {
                    self.tbl_cell.push('\n');
                }
                for run in &runs {
                    if let Some(text) = run.get("text").and_then(Value::as_str) {
                        self.tbl_cell.push_str(text);
                    }
                }
            }
            return;
        }
        if self.tbl_depth > 0 {
            // Paragraphs outside cells (rare) still count as cell-ish text.
            for run in &runs {
                if let Some(text) = run.get("text").and_then(Value::as_str) {
                    self.tbl_cell.push_str(text);
                }
            }
            return;
        }

        if text_len == 0 || runs.iter().all(|run| {
            run.get("text").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty()
        }) {
            return;
        }

        let kind = if self.para_list {
            "li"
        } else if let Some(level) = self.heading_level() {
            return_heading(level)
        } else {
            "p"
        };
        let mut block = json!({ "t": kind, "runs": runs });
        let map = block.as_object_mut().expect("block is an object");
        if kind == "li" {
            map.insert("level".to_string(), json!(self.para_level));
        }
        if !self.para_align.is_empty() && self.para_align != "left" && self.para_align != "both" {
            map.insert("align".to_string(), json!(self.para_align));
        }
        self.push_block(block);
    }

    fn heading_level(&self) -> Option<u8> {
        if self.para_style.is_empty() {
            return self.para_outline.and_then(|level| (level <= 5).then_some(level + 1));
        }
        let style_name = self
            .styles
            .get(&self.para_style)
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_default();
        let id = self.para_style.to_ascii_lowercase();
        let probe = if style_name.is_empty() { id.as_str() } else { style_name.as_str() };
        for prefix in ["heading", "标题"] {
            if let Some(rest) = probe.strip_prefix(prefix) {
                let rest = rest.trim().trim_start_matches(['-', ' ']);
                if let Ok(level) = rest.parse::<u8>() {
                    if (1..=6).contains(&level) {
                        return Some(level);
                    }
                }
            }
        }
        match probe {
            "title" | "标题" => Some(1),
            "subtitle" | "副标题" => Some(2),
            _ => {
                // Chinese Word names built-in headings "1".."9".
                if let Ok(level) = probe.parse::<u8>() {
                    if (1..=6).contains(&level) {
                        return Some(level);
                    }
                }
                self.para_outline.and_then(|level| (level <= 5).then_some(level + 1))
            }
        }
    }

    fn push_image(&mut self, rid: &str) {
        if self.in_tc {
            return;
        }
        let Some(rel) = self.rels.get(rid) else { return };
        if rel.external {
            return;
        }
        let Some(name) = media_entry(&rel.target) else { return };
        let Some(bytes) = self.zip.entry(&name) else { return };
        if bytes.len() > MAX_IMAGE || self.image_bytes + bytes.len() > MAX_IMAGES_TOTAL {
            if !self.warnings.iter().any(|item| item.contains("图片")) {
                self.warnings.push("部分图片过大，未在预览中显示".to_string());
            }
            return;
        }
        let Some(mime) = image_mime(&name) else {
            if !self.warnings.iter().any(|item| item.contains("图片格式")) {
                self.warnings.push("部分图片格式（如 EMF/WMF）暂不支持预览".to_string());
            }
            return;
        };
        self.image_bytes += bytes.len();
        let src = format!("data:{};base64,{}", mime, base64(&bytes));
        let mut block = json!({ "t": "img", "src": src });
        if self.extent.0 > 0 && self.extent.1 > 0 {
            let map = block.as_object_mut().expect("image is an object");
            map.insert(
                "w".to_string(),
                json!((self.extent.0 as f64 / EMU_PER_PX).round() as u64),
            );
            map.insert(
                "h".to_string(),
                json!((self.extent.1 as f64 / EMU_PER_PX).round() as u64),
            );
        }
        self.push_block(block);
    }

    fn push_block(&mut self, block: Value) {
        if self.blocks.len() >= MAX_BLOCKS {
            if !self.warnings.iter().any(|item| item.contains("过长")) {
                self.warnings.push("文档过长，仅显示前 20000 段内容".to_string());
            }
            return;
        }
        self.blocks.push(block);
    }
}

fn return_heading(level: u8) -> &'static str {
    match level {
        1 => "h1",
        2 => "h2",
        3 => "h3",
        4 => "h4",
        5 => "h5",
        _ => "h6",
    }
}

fn flag(e: &BytesStart) -> bool {
    match attr(e, "val") {
        Some(value) => !matches!(value.as_str(), "0" | "false" | "none" | "off"),
        None => true,
    }
}

fn local_is(e: &BytesStart, name: &str) -> bool {
    e.local_name().as_ref() == name
}

fn local_is_end(e: &quick_xml::events::BytesEnd, name: &str) -> bool {
    e.local_name().as_ref() == name
}

fn parse_rels(xml: &[u8]) -> HashMap<String, Rel> {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut map = HashMap::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_is(&e, "Relationship") {
                    let id = attr(&e, "Id").unwrap_or_default();
                    let target = attr(&e, "Target").unwrap_or_default();
                    let external = attr(&e, "TargetMode")
                        .map(|value| value.eq_ignore_ascii_case("External"))
                        .unwrap_or(false);
                    if !id.is_empty() && !target.is_empty() {
                        map.insert(id, Rel { target, external });
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    map
}

fn parse_styles(xml: &[u8]) -> HashMap<String, String> {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut map = HashMap::new();
    let mut current = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if local_is(&e, "style") {
                    current = attr(&e, "styleId").unwrap_or_default();
                } else if local_is(&e, "name") && !current.is_empty() {
                    if let Some(value) = attr(&e, "val") {
                        map.insert(current.clone(), value);
                    }
                }
            }
            Ok(Event::End(e)) => {
                if local_is_end(&e, "style") {
                    current.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    map
}

/// `word/media/image1.png` style path for a relationship target.
fn media_entry(target: &str) -> Option<String> {
    let mut parts: Vec<&str> = vec!["word"];
    let normalized = target.replace('\\', "/");
    for segment in normalized.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.len() < 2 {
        return None;
    }
    Some(parts.join("/"))
}

// ---------------------------------------------------------------- doc (Word 97)

/// Convert a `.doc` to `.docx` through the locally installed Word. Results are
/// cached in the temp directory, keyed by path, size and mtime, so reopening a
/// file does not start Word again. Returns `None` when Word is unavailable or
/// the conversion fails; callers then fall back to plain text extraction.
fn converted_docx(path: &Path) -> Option<Vec<u8>> {
    if !cfg!(windows) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let key = {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut hasher);
        meta.len().hash(&mut hasher);
        crate::fsutil::mtime_ms(&meta).to_bits().hash(&mut hasher);
        hasher.finish()
    };
    let dir = std::env::temp_dir().join("filedock-doc-cache");
    std::fs::create_dir_all(&dir).ok()?;
    let target = dir.join(format!("{:016x}.docx", key));
    if let Ok(bytes) = std::fs::read(&target) {
        if bytes.starts_with(b"PK\x03\x04") {
            return Some(bytes);
        }
    }

    let quote = |value: &str| value.replace('\'', "''");
    let script = format!(
        "$ErrorActionPreference='Stop'; \
         $word=New-Object -ComObject Word.Application; \
         $word.Visible=$false; $word.DisplayAlerts=0; \
         try {{ $doc=$word.Documents.Open('{}',$false,$true); \
                 $doc.SaveAs([ref]'{}',[ref]16); $doc.Close(0) }} \
         finally {{ $word.Quit() }}",
        quote(&path.to_string_lossy()),
        quote(&target.to_string_lossy())
    );
    let mut child = std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            &script,
        ])
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(25);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                break;
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
            _ => {
                let _ = child.kill();
                return None;
            }
        }
    }
    let bytes = std::fs::read(&target).ok()?;
    if bytes.starts_with(b"PK\x03\x04") {
        Some(bytes)
    } else {
        None
    }
}

fn read_doc(data: &[u8]) -> ApiResult<Value> {
    let mut file = cfb::CompoundFile::open(std::io::Cursor::new(data))
        .map_err(|err| ApiError::new(415, format!("无法读取 Word 文档：{}", err)))?;
    let word = read_stream(&mut file, "WordDocument")?;
    if word.len() < 0x200 {
        return Err(ApiError::new(415, "Word 文档内容不完整"));
    }
    if le_u16(&word, 0) != Some(0xA5EC) {
        return Err(ApiError::new(415, "不是 Word 97-2003 文档"));
    }
    let flags = le_u16(&word, 0x0A).unwrap_or(0);
    if flags & 0x0100 != 0 {
        return Err(ApiError::new(415, "文档已加密，无法预览".to_string()));
    }
    let table_name = if flags & 0x0200 != 0 { "1Table" } else { "0Table" };
    let table = read_stream(&mut file, table_name).unwrap_or_default();

    // FIB: skip FibBase, then csw words, cslw longs and the fc/lcb pair count.
    let mut pos = 0x20usize;
    let csw = le_u16(&word, pos).ok_or_else(|| ApiError::new(415, "Word 文档头损坏"))? as usize;
    pos = pos.saturating_add(2 + csw * 2);
    let cslw = le_u16(&word, pos).ok_or_else(|| ApiError::new(415, "Word 文档头损坏"))? as usize;
    pos = pos.saturating_add(2 + cslw * 4);
    let pairs = le_u16(&word, pos).ok_or_else(|| ApiError::new(415, "Word 文档头损坏"))? as usize;
    pos = pos.saturating_add(2);
    if pairs <= 33 {
        return Err(ApiError::new(415, "Word 文档缺少文本索引"));
    }
    let fc_clx = le_u32(&word, pos + 33 * 8).ok_or_else(|| ApiError::new(415, "Word 文档头损坏"))? as usize;
    let lcb_clx = le_u32(&word, pos + 33 * 8 + 4).ok_or_else(|| ApiError::new(415, "Word 文档头损坏"))? as usize;
    let clx = table
        .get(fc_clx..fc_clx.saturating_add(lcb_clx))
        .filter(|slice| !slice.is_empty())
        .ok_or_else(|| ApiError::new(415, "Word 文档缺少文本索引"))?;

    let raw = piece_text(clx, &word)?;
    let paragraphs = split_doc_paragraphs(&raw);
    let blocks: Vec<Value> = paragraphs
        .into_iter()
        .map(|text| json!({ "t": "p", "runs": [{ "text": text }] }))
        .collect();

    Ok(json!({
        "format": "doc",
        "blocks": blocks,
        "warnings": ["旧版 .doc 仅提取文字，表格、图片与分栏不会保留"]
    }))
}

fn read_stream<R: Read + std::io::Seek>(
    file: &mut cfb::CompoundFile<R>,
    name: &str,
) -> ApiResult<Vec<u8>> {
    let stream = file
        .open_stream(name)
        .map_err(|err| ApiError::new(415, format!("无法读取 Word 文档数据：{}", err)))?;
    let mut data = Vec::new();
    stream
        .take(MAX_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(|err| ApiError::new(415, format!("无法读取 Word 文档数据：{}", err)))?;
    if data.len() as u64 > MAX_BYTES {
        return Err(ApiError::new(413, "文档超过 64MB，无法预览"));
    }
    Ok(data)
}

/// Walk the CLX to find the piece table (PlcPcd), then stitch the pieces back
/// into one string. Compressed pieces are 8-bit characters in the document's
/// ANSI code page; GBK covers ASCII and Chinese, which is what this build sees.
fn piece_text(clx: &[u8], word: &[u8]) -> ApiResult<String> {
    let mut index = 0usize;
    let mut plc: Option<&[u8]> = None;
    while index < clx.len() {
        match clx[index] {
            0x01 => {
                let Some(size) = le_u16(clx, index + 1) else { break };
                index += 3 + size as usize;
            }
            0x02 => {
                let Some(size) = le_u32(clx, index + 1) else { break };
                let start = index + 5;
                let end = start.saturating_add(size as usize).min(clx.len());
                plc = Some(&clx[start..end]);
                break;
            }
            _ => break,
        }
    }
    let plc = plc.ok_or_else(|| ApiError::new(415, "Word 文档缺少文本索引"))?;
    if plc.len() < 4 {
        return Err(ApiError::new(415, "Word 文档缺少文本索引"));
    }
    let count = (plc.len() - 4) / 12;
    if count == 0 {
        return Err(ApiError::new(415, "Word 文档不包含可读取的文字"));
    }

    let mut text = String::new();
    for piece in 0..count {
        let Some(cp_start) = le_u32(plc, piece * 4) else { break };
        let Some(cp_end) = le_u32(plc, (piece + 1) * 4) else { break };
        let chars = cp_end.saturating_sub(cp_start) as usize;
        if chars == 0 {
            continue;
        }
        let pcd = 4 * (count + 1) + piece * 8;
        let Some(fc_raw) = le_u32(plc, pcd + 2) else { break };
        let compressed = fc_raw & 0x4000_0000 != 0;
        let fc = if compressed {
            (fc_raw & 0x3FFF_FFFF) as usize / 2
        } else {
            (fc_raw & 0x3FFF_FFFF) as usize
        };
        if compressed {
            let Some(bytes) = word.get(fc..fc.saturating_add(chars)) else { break };
            let (decoded, _, _) = GBK.decode(bytes);
            push_limited(&mut text, decoded.as_ref());
        } else {
            let bytes = chars.saturating_mul(2);
            let Some(slice) = word.get(fc..fc.saturating_add(bytes)) else { break };
            let units: Vec<u16> = slice
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            push_limited(&mut text, &String::from_utf16_lossy(&units));
        }
        if text.len() > MAX_TEXT {
            break;
        }
    }
    if text.is_empty() {
        return Err(ApiError::new(415, "Word 文档不包含可读取的文字"));
    }
    Ok(text)
}

fn push_limited(target: &mut String, text: &str) {
    if target.len() >= MAX_TEXT {
        return;
    }
    let room = MAX_TEXT - target.len();
    if text.len() <= room {
        target.push_str(text);
    } else {
        let mut cut = room;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        target.push_str(&text[..cut]);
    }
}

fn split_doc_paragraphs(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in raw.chars() {
        match ch {
            '\r' => {
                push_paragraph(&mut out, &mut current);
            }
            '\u{07}' => {
                // Cell and row marks end a line, so cells stay on their own row.
                push_paragraph(&mut out, &mut current);
            }
            '\u{0b}' | '\u{0c}' => current.push('\n'),
            '\u{1e}' => current.push('-'),
            '\u{1f}' | '\u{05}' | '\u{13}' | '\u{14}' | '\u{15}' => {}
            value if (value as u32) < 0x20 && value != '\n' && value != '\t' => {}
            value => current.push(value),
        }
    }
    push_paragraph(&mut out, &mut current);
    out
}

fn push_paragraph(out: &mut Vec<String>, current: &mut String) {
    let text = current.trim_end().to_string();
    current.clear();
    if !text.trim().is_empty() {
        out.push(text);
    }
}
