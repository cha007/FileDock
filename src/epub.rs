//! Read-only EPUB preview.
//!
//! An EPUB is a zip with `META-INF/container.xml` pointing at an OPF package;
//! the package lists the spine (reading order) of XHTML chapters. Chapters are
//! flattened into the same block list the Word viewer renders, with inline
//! images inlined as data URLs.

use crate::error::{ApiError, ApiResult};
use crate::pack::{
    self, attr, base64, entry_dir, image_mime, resolve_entry, Zip, MAX_BYTES, MAX_IMAGE,
};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

const MAX_CHAPTERS: usize = 300;
const MAX_BLOCKS: usize = 20_000;
const MAX_TEXT: usize = 4 * 1024 * 1024;
const MAX_IMAGES_TOTAL: usize = 16 * 1024 * 1024;
const MAX_CSS: usize = 128 * 1024;

pub fn open(path: &Path) -> ApiResult<Value> {
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        return Err(ApiError::bad_request("这是一个文件夹"));
    }
    pack::check_file(meta.len())?;
    let data = std::fs::read(path)?;
    if !data.starts_with(b"PK\x03\x04") {
        return Err(ApiError::new(415, "不是有效的 EPUB 电子书"));
    }
    let mut doc = read_epub(&data)?;
    if let Value::Object(map) = &mut doc {
        map.insert("size".to_string(), json!(meta.len()));
        map.insert("mtime".to_string(), json!(crate::fsutil::mtime_ms(&meta)));
    }
    Ok(doc)
}

struct ManifestItem {
    href: String,
    media_type: String,
}

fn read_epub(data: &[u8]) -> ApiResult<Value> {
    let zip = Zip::new(data);
    let container = zip
        .entry("META-INF/container.xml")
        .ok_or_else(|| ApiError::new(415, "无法读取电子书目录（缺少 container.xml）"))?;
    let rootfile = parse_container(&container)
        .ok_or_else(|| ApiError::new(415, "无法定位电子书内容（OPF）"))?;
    let opf_bytes = zip
        .entry(&rootfile)
        .ok_or_else(|| ApiError::new(415, "电子书内容文件缺失"))?;
    let package = parse_opf(&opf_bytes);
    if package.spine.is_empty() {
        return Err(ApiError::new(415, "电子书没有可阅读的章节"));
    }
    let base = entry_dir(&rootfile);

    let mut warnings = Vec::new();
    let mut chapters = Vec::new();
    let mut text_total = 0usize;
    let mut blocks_total = 0usize;
    let mut images_total = 0usize;

    for idref in package.spine.iter().take(MAX_CHAPTERS) {
        if blocks_total >= MAX_BLOCKS || text_total >= MAX_TEXT {
            warnings.push("电子书较长，仅显示前面的章节".to_string());
            break;
        }
        let Some(item) = package.manifest.get(idref) else { continue };
        if !item.media_type.contains("html") {
            continue;
        }
        let Some(entry) = resolve_entry(base, &item.href) else { continue };
        let Some(bytes) = zip.entry(&entry) else { continue };
        if bytes.len() > MAX_BYTES as usize {
            continue;
        }
        let mut parser = ChapterParser::new(&zip, &entry, &mut images_total);
        parser.run(&String::from_utf8_lossy(&bytes));
        if parser.blocks.is_empty() {
            continue;
        }
        text_total += parser.text_len;
        blocks_total += parser.blocks.len();
        let title = if parser.title.trim().is_empty() {
            format!("第 {} 章", chapters.len() + 1)
        } else {
            parser.title.trim().to_string()
        };
        chapters.push(json!({ "title": title, "blocks": parser.blocks }));
        for warning in parser.warnings {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    if chapters.is_empty() {
        return Err(ApiError::new(415, "电子书没有可显示的正文"));
    }
    if package.spine.len() > MAX_CHAPTERS {
        warnings.push(format!("章节较多，仅显示前 {} 章", MAX_CHAPTERS));
    }
    let css = collect_css(&zip, &package, base);

    Ok(json!({
        "format": "epub",
        "title": package.title,
        "author": package.author,
        "css": css,
        "chapters": chapters,
        "warnings": warnings,
    }))
}

/// Concatenate the book's stylesheets and rewrite every selector so the rules
/// only apply inside the reader container (`.epub-doc`). At-rules and remote
/// references are dropped: they either depend on the page shell or would hit
/// the network from a local file.
fn collect_css(zip: &Zip, package: &Package, base: &str) -> String {
    let mut items: Vec<&ManifestItem> = package
        .manifest
        .values()
        .filter(|item| item.media_type.contains("css"))
        .collect();
    items.sort_by(|a, b| a.href.cmp(&b.href));
    let mut css = String::new();
    for item in items {
        let Some(entry) = resolve_entry(base, &item.href) else { continue };
        let Some(bytes) = zip.entry(&entry) else { continue };
        if bytes.len() > 256 * 1024 {
            continue;
        }
        css.push_str(&String::from_utf8_lossy(&bytes));
        css.push('\n');
        if css.len() > MAX_CSS {
            break;
        }
    }
    scope_css(&css)
}

fn scope_css(css: &str) -> String {
    let mut out = String::new();
    let mut rest = strip_comments(css);
    while let Some(open) = rest.find('{') {
        let selector = rest[..open].trim().to_string();
        let Some(close) = rest[open + 1..].find('}') else { break };
        let body = rest[open + 1..open + 1 + close].trim().to_string();
        rest = rest[open + 1 + close + 1..].to_string();
        if selector.starts_with('@') || selector.is_empty() || body.is_empty() {
            continue;
        }
        if body.contains("url(") || body.contains("@import") {
            continue;
        }
        let scoped: Vec<String> = selector
            .split(',')
            .filter_map(|part| scope_selector(part.trim()))
            .collect();        if scoped.is_empty() {
            continue;
        }
        out.push_str(&scoped.join(", "));
        out.push('{');
        out.push_str(&body);
        out.push_str("}\n");
        if out.len() > MAX_CSS {
            break;
        }
    }
    out
}

fn scope_selector(selector: &str) -> Option<String> {
    let lower = selector.to_ascii_lowercase();
    if lower.is_empty()
        || lower.contains(':')
        || lower.contains('>')
        || lower.contains('+')
        || lower.contains('~')
        || lower.starts_with('@')
    {
        return None;
    }
    for root in ["html body", "body", "html", ":root"] {
        if lower == root {
            return Some(".epub-doc".to_string());
        }
        if let Some(tail) = lower.strip_prefix(root) {
            if tail.starts_with(' ') || tail.starts_with('.') || tail.starts_with('#') {
                return Some(format!(".epub-doc{}", tail));
            }
        }
    }
    if lower.starts_with('*') {
        return Some(format!(".epub-doc {}", selector));
    }
    Some(format!(".epub-doc {}", selector))
}

fn strip_comments(css: &str) -> String {
    let mut out = String::with_capacity(css.len());
    let mut rest = css;
    while let Some(start) = rest.find("/*") {
        out.push_str(&rest[..start]);
        match rest[start + 2..].find("*/") {
            Some(end) => rest = &rest[start + 2 + end + 2..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

fn parse_container(xml: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "rootfile" {
                    if let Some(path) = attr(&e, "full-path") {
                        return Some(path.replace('\\', "/").trim_start_matches('/').to_string());
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    None
}

struct Package {
    title: String,
    author: String,
    manifest: HashMap<String, ManifestItem>,
    spine: Vec<String>,
}

fn parse_opf(xml: &[u8]) -> Package {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut package = Package {
        title: String::new(),
        author: String::new(),
        manifest: HashMap::new(),
        spine: Vec::new(),
    };
    let mut field = String::new();
    let mut in_text = false;
    let mut meta = String::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "title" | "creator" => {
                        field = name;
                        in_text = true;
                        meta.clear();
                    }
                    "item" => {
                        let id = attr(&e, "id").unwrap_or_default();
                        let href = attr(&e, "href").unwrap_or_default();
                        let media_type = attr(&e, "media-type").unwrap_or_default();
                        if !id.is_empty() && !href.is_empty() {
                            package.manifest.insert(id, ManifestItem { href, media_type });
                        }
                    }
                    "itemref" => {
                        if let Some(idref) = attr(&e, "idref") {
                            if attr(&e, "linear").map(|value| value != "no").unwrap_or(true) {
                                package.spine.push(idref);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "item" => {
                        let id = attr(&e, "id").unwrap_or_default();
                        let href = attr(&e, "href").unwrap_or_default();
                        let media_type = attr(&e, "media-type").unwrap_or_default();
                        if !id.is_empty() && !href.is_empty() {
                            package.manifest.insert(id, ManifestItem { href, media_type });
                        }
                    }
                    "itemref" => {
                        if let Some(idref) = attr(&e, "idref") {
                            if attr(&e, "linear").map(|value| value != "no").unwrap_or(true) {
                                package.spine.push(idref);
                            }
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Text(e)) => {
                if in_text {
                    meta.push_str(&e.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if in_text {
                    crate::pack::push_ref(&mut meta, &e);
                }
            }
            Ok(Event::End(e)) => {
                if matches!(e.local_name().as_ref(), "title" | "creator") {
                    in_text = false;
                    let value = meta.trim().to_string();
                    if !value.is_empty() {
                        match field.as_str() {
                            "title" if package.title.is_empty() => package.title = value,
                            "creator" if package.author.is_empty() => package.author = value,
                            _ => {}
                        }
                    }
                    meta.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    package
}

// ---------------------------------------------------------------- XHTML

struct ChapterParser<'z, 'a> {
    zip: &'a Zip<'z>,
    entry: &'a str,
    dir: String,
    image_budget: &'a mut usize,

    title: String,
    blocks: Vec<Value>,
    warnings: Vec<String>,
    text_len: usize,

    heading: u8,
    block: Option<Block>,
    runs: Vec<Value>,
    run_text: String,
    text_total: usize,

    bold: usize,
    italic: usize,
    underline: usize,
    strike: usize,
    code: usize,
    link: Option<String>,
    link_depth: usize,

    skip: usize,

    // table
    tbl_depth: usize,
    in_tr: bool,
    in_tc: bool,
    tbl_rows: Vec<Value>,
    tbl_row: Vec<String>,
    tbl_cell: String,

    in_pre: bool,
    ruby_start: Option<usize>,
    in_rt: bool,
    rt_text: String,
    block_class: String,
}

struct Block {
    kind: &'static str,
    level: u8,
}

impl<'z, 'a> ChapterParser<'z, 'a> {
    fn new(zip: &'a Zip<'z>, entry: &'a str, image_budget: &'a mut usize) -> Self {
        Self {
            zip,
            entry,
            dir: entry_dir(entry).to_string(),
            image_budget,
            title: String::new(),
            blocks: Vec::new(),
            warnings: Vec::new(),
            text_len: 0,
            heading: 0,
            block: None,
            runs: Vec::new(),
            run_text: String::new(),
            text_total: 0,
            bold: 0,
            italic: 0,
            underline: 0,
            strike: 0,
            code: 0,
            link: None,
            link_depth: 0,
            skip: 0,
            tbl_depth: 0,
            in_tr: false,
            in_tc: false,
            tbl_rows: Vec::new(),
            tbl_row: Vec::new(),
            tbl_cell: String::new(),
            in_pre: false,
            ruby_start: None,
            in_rt: false,
            rt_text: String::new(),
            block_class: String::new(),
        }
    }

    fn run(&mut self, xml: &str) {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(false);
        let mut buf = Vec::new();
        let mut failed = false;
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Start(e)) => {
                    let name = e.local_name().as_ref().to_ascii_lowercase();
                    self.start(&name, &e);
                }
                Ok(Event::Empty(e)) => {
                    let name = e.local_name().as_ref().to_ascii_lowercase();
                    self.start(&name, &e);
                    self.end(&name);
                }
                Ok(Event::End(e)) => {
                    let name = e.local_name().as_ref().to_ascii_lowercase();
                    self.end(&name);
                }
                Ok(Event::Text(e)) => {
                    if self.skip == 0 {
                        let text = e.xml_content(XmlVersion::Implicit1_0);
                        self.push_text(&text);
                    }
                }
                Ok(Event::CData(e)) => {
                    if self.skip == 0 {
                        let text = e.xml_content(XmlVersion::Implicit1_0);
                        self.push_text(&text);
                    }
                }
                Ok(Event::GeneralRef(e)) => {
                    if self.skip == 0 {
                        let mut text = String::new();
                        crate::pack::push_ref(&mut text, &e);
                        self.push_text(&text);
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => {
                    failed = true;
                    break;
                }
                _ => {}
            }
            buf.clear();
        }
        self.flush();
        if failed {
            // Malformed XHTML is common in older books: fall back to a tag
            // stripper so the chapter still reads.
            let mut fallback = ChapterParser::new(self.zip, self.entry, self.image_budget);
            fallback.strip(xml);
            if fallback.blocks.len() > self.blocks.len() {
                self.blocks = fallback.blocks;
                self.title = fallback.title;
                self.text_len = fallback.text_len;
                self.warnings
                    .push("章节 HTML 不规范，已按纯文本提取".to_string());
            }
        }
    }

    fn start(&mut self, name: &str, e: &BytesStart) {
        let class = attr(e, "class").unwrap_or_default();
        match name {
            "head" | "style" | "script" | "svg" | "nav" => self.skip += 1,
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.flush();
                self.block_class = class.clone();
                self.heading = name[1..].parse::<u8>().unwrap_or(1);
                self.block = Some(Block {
                    kind: match self.heading {
                        1 => "h1",
                        2 => "h2",
                        3 => "h3",
                        4 => "h4",
                        5 => "h5",
                        _ => "h6",
                    },
                    level: self.heading,
                });
            }
            "p" | "div" | "section" | "article" | "blockquote" | "figcaption" | "dd" | "dt" => {
                self.flush();
                self.block_class = class.clone();
                self.block = Some(Block { kind: "p", level: 0 });
            }
            "li" => {
                self.flush();
                self.block_class = class.clone();
                self.block = Some(Block { kind: "li", level: 0 });
            }
            "pre" => {
                self.flush();
                self.block_class = class.clone();
                self.in_pre = true;
                self.block = Some(Block { kind: "p", level: 0 });
                self.code += 1;
            }
            "br" => self.push_text("\n"),
            "strong" | "b" => {
                self.break_run();
                self.bold += 1;
            }
            "em" | "i" => {
                self.break_run();
                self.italic += 1;
            }
            "u" => {
                self.break_run();
                self.underline += 1;
            }
            "s" | "strike" | "del" => {
                self.break_run();
                self.strike += 1;
            }
            "code" | "kbd" | "samp" => {
                self.break_run();
                self.code += 1;
            }
            "a" => {
                self.break_run();
                self.link_depth += 1;
                self.link = attr(e, "href").filter(|href| !href.starts_with('#'));
            }
            "img" => self.push_image(e),
            "ruby" => {
                self.break_run();
                self.ruby_start = Some(self.runs.len());
            }
            "rt" => {
                self.break_run();
                self.in_rt = true;
                self.rt_text.clear();
            }
            "rp" => self.skip += 1,
            "table" => {
                self.flush();
                self.tbl_depth += 1;
                if self.tbl_depth == 1 {
                    self.tbl_rows.clear();
                }
            }
            "tr" => {
                if self.tbl_depth == 1 {
                    self.in_tr = true;
                    self.tbl_row.clear();
                }
            }
            "td" | "th" => {
                if self.tbl_depth == 1 {
                    self.in_tc = true;
                    self.tbl_cell.clear();
                }
            }
            _ => {}
        }
    }

    fn end(&mut self, name: &str) {
        match name {
            "head" | "style" | "script" | "svg" | "nav" => self.skip = self.skip.saturating_sub(1),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "section" | "article"
            | "blockquote" | "figcaption" | "dd" | "dt" | "li" => {
                if self.heading > 0 && name.starts_with('h') && self.title.is_empty() {
                    let text = self.current_text();
                    if !text.trim().is_empty() {
                        self.title = text.trim().to_string();
                    }
                }
                self.flush();
                self.heading = 0;
            }
            "pre" => {
                self.flush();
                self.in_pre = false;
                self.code = self.code.saturating_sub(1);
            }
            "strong" | "b" => {
                self.break_run();
                self.bold = self.bold.saturating_sub(1);
            }
            "em" | "i" => {
                self.break_run();
                self.italic = self.italic.saturating_sub(1);
            }
            "u" => {
                self.break_run();
                self.underline = self.underline.saturating_sub(1);
            }
            "s" | "strike" | "del" => {
                self.break_run();
                self.strike = self.strike.saturating_sub(1);
            }
            "code" | "kbd" | "samp" => {
                self.break_run();
                self.code = self.code.saturating_sub(1);
            }
            "a" => {
                self.break_run();
                self.link_depth = self.link_depth.saturating_sub(1);
                if self.link_depth == 0 {
                    self.link = None;
                }
            }
            "tr" => {
                if self.tbl_depth == 1 {
                    self.in_tr = false;
                    self.tbl_rows.push(json!({
                        "header": self.tbl_rows.is_empty(),
                        "cells": std::mem::take(&mut self.tbl_row),
                    }));
                }
            }
            "td" | "th" => {
                if self.tbl_depth == 1 {
                    self.in_tc = false;
                    self.tbl_row.push(self.tbl_cell.split_whitespace().collect::<Vec<_>>().join(" "));
                    self.tbl_cell.clear();
                }
            }
            "table" => {
                if self.tbl_depth == 1 && !self.tbl_rows.is_empty() {
                    let rows = std::mem::take(&mut self.tbl_rows);
                    self.blocks.push(json!({ "t": "table", "rows": rows }));
                }
                self.tbl_depth = self.tbl_depth.saturating_sub(1);
            }
            "rt" => {
                self.in_rt = false;
                let note = self.rt_text.trim().to_string();
                self.rt_text.clear();
                if !note.is_empty() {
                    let from = self.ruby_start.unwrap_or(0).min(self.runs.len());
                    if let Some(run) = self.runs.get_mut(from) {
                        if let Some(map) = run.as_object_mut() {
                            map.insert("rt".to_string(), json!(note));
                        }
                    }
                }
            }
            "rp" => self.skip = self.skip.saturating_sub(1),
            "ruby" => {
                self.flush_run();
                self.ruby_start = None;
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if self.skip > 0 || self.text_total >= MAX_TEXT {
            return;
        }
        let value = clean_entities(text);
        if value.is_empty() {
            return;
        }
        self.text_total += value.len();
        self.text_len += value.len();
        if self.in_rt {
            self.rt_text.push_str(&value);
            return;
        }
        if self.in_tc {
            self.tbl_cell.push_str(&value);
            return;
        }
        if self.block.is_none() {
            if value.trim().is_empty() {
                return;
            }
            self.block = Some(Block { kind: "p", level: 0 });
        }
        self.run_text.push_str(&value);
    }

    fn current_text(&self) -> String {
        let mut out = String::new();
        for run in &self.runs {
            if let Some(text) = run.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
        out.push_str(&self.run_text);
        out
    }

    fn flush(&mut self) {
        let Some(block) = self.block.take() else {
            self.run_text.clear();
            self.runs.clear();
            return;
        };
        if self.in_pre {
            let trimmed = self.run_text.trim_end_matches('\n').to_string();
            self.run_text = trimmed;
        }
        self.flush_run();
        if self.runs.is_empty() {
            return;
        }
        let only_space = self.runs.iter().all(|run| {
            run.get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
        });
        if only_space {
            self.runs.clear();
            return;
        }
        if self.blocks.len() >= MAX_BLOCKS {
            self.runs.clear();
            return;
        }
        let kind = block.kind;
        let level = block.level;
        let mut value = json!({ "t": kind, "runs": std::mem::take(&mut self.runs) });
        if !self.block_class.trim().is_empty() {
            value
                .as_object_mut()
                .expect("block is an object")
                .insert("cls".to_string(), json!(self.block_class.trim()));
        }
        self.block_class.clear();
        if kind == "li" {
            value
                .as_object_mut()
                .expect("block is an object")
                .insert("level".to_string(), json!(level));
        }
        self.blocks.push(value);
    }

    /// Close the pending text into a run carrying the current inline style.
    fn flush_run(&mut self) {
        let text = std::mem::take(&mut self.run_text);
        if text.is_empty() {
            return;
        }
        let mut run = json!({ "text": text });
        let map = run.as_object_mut().expect("run is an object");
        if self.bold > 0 {
            map.insert("bold".to_string(), json!(true));
        }
        if self.italic > 0 {
            map.insert("italic".to_string(), json!(true));
        }
        if self.underline > 0 {
            map.insert("underline".to_string(), json!(true));
        }
        if self.strike > 0 {
            map.insert("strike".to_string(), json!(true));
        }
        if self.code > 0 {
            map.insert("code".to_string(), json!(true));
        }
        if let Some(href) = &self.link {
            map.insert("href".to_string(), json!(href));
        }
        self.runs.push(run);
    }

    fn break_run(&mut self) {
        if self.block.is_some() {
            self.flush_run();
        }
    }

    fn push_image(&mut self, e: &BytesStart) {
        let Some(src) = attr(e, "src") else { return };
        let Some(entry) = resolve_entry(&self.dir, &src) else { return };
        let Some(bytes) = self.zip.entry(&entry) else { return };
        if bytes.len() > MAX_IMAGE || *self.image_budget + bytes.len() > MAX_IMAGES_TOTAL {
            if !self.warnings.iter().any(|item| item.contains("图片")) {
                self.warnings.push("部分图片过大，未显示".to_string());
            }
            return;
        }
        let Some(mime) = image_mime(&entry) else { return };
        *self.image_budget += bytes.len();
        self.flush();
        self.blocks.push(json!({
            "t": "img",
            "src": format!("data:{};base64,{}", mime, base64(&bytes)),
        }));
        if self.title.is_empty() {
            if let Some(alt) = attr(e, "alt") {
                if !alt.trim().is_empty() {
                    self.title = alt.trim().to_string();
                }
            }
        }
    }

    /// Last-resort text extraction for chapters that are not well-formed XML.
    fn strip(&mut self, xml: &str) {
        let mut text = String::new();
        let mut in_tag = false;
        let mut closing = false;
        let mut tag = String::new();
        let mut skip = 0usize;
        for ch in xml.chars() {
            if in_tag {
                if ch == '>' {
                    in_tag = false;
                    let name = tag
                        .trim()
                        .trim_start_matches('/')
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    let name = name.split('>').next().unwrap_or("");
                    if skip == 0 {
                        if matches!(name, "p" | "div" | "br" | "li" | "h1" | "h2" | "h3" | "tr") {
                            text.push('\n');
                        }
                    }
                    if matches!(name, "style" | "script" | "head") {
                        if closing {
                            skip = skip.saturating_sub(1);
                        } else {
                            skip += 1;
                        }
                    }
                    tag.clear();
                } else {
                    if ch == '/' && tag.trim().is_empty() {
                        closing = true;
                    }
                    tag.push(ch);
                }
                continue;
            }
            if ch == '<' {
                in_tag = true;
                closing = false;
                tag.clear();
                continue;
            }
            if skip == 0 {
                text.push(ch);
            }
        }
        for line in text.lines() {
            let line = clean_entities(line).trim().to_string();
            if line.is_empty() {
                continue;
            }
            if self.title.is_empty() {
                self.title = line.chars().take(80).collect();
            }
            self.text_len += line.len();
            self.blocks.push(json!({ "t": "p", "runs": [{ "text": line }] }));
        }
    }
}

/// EPUB text often carries `&nbsp;` and friends, which are not XML entities.
fn clean_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    text.replace("&nbsp;", " ")
        .replace("&#160;", " ")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "…")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”")
        .replace("&lsquo;", "‘")
        .replace("&rsquo;", "’")
        .replace("&amp;", "&")
}
