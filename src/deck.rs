//! Read-only outline preview for PowerPoint presentations (`.pptx` / `.pptm`).
//!
//! Slides are OOXML parts listed by `ppt/presentation.xml`. The viewer keeps
//! the slide order and extracts titles, body paragraphs (with their bullet
//! level), tables and pictures. Real layout engines are out of scope: this is
//! an outline, not a renderer.

use crate::error::{ApiError, ApiResult};
use crate::pack::{self, attr, attr_q, base64, image_mime, resolve_entry, Zip, MAX_IMAGE};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

const MAX_SLIDES: usize = 200;
const MAX_BLOCKS: usize = 400;
const MAX_TEXT: usize = 4 * 1024 * 1024;
const MAX_IMAGES_TOTAL: usize = 16 * 1024 * 1024;
const EMU_PER_PX: f64 = 9525.0;

pub fn open(path: &Path) -> ApiResult<Value> {
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        return Err(ApiError::bad_request("这是一个文件夹"));
    }
    pack::check_file(meta.len())?;
    let data = std::fs::read(path)?;
    if !data.starts_with(b"PK\x03\x04") {
        return Err(ApiError::new(415, "不是有效的 PowerPoint 演示文稿"));
    }
    let mut doc = read_pptx(&data)?;
    if let Value::Object(map) = &mut doc {
        map.insert("size".to_string(), json!(meta.len()));
        map.insert("mtime".to_string(), json!(crate::fsutil::mtime_ms(&meta)));
    }
    Ok(doc)
}

fn read_pptx(data: &[u8]) -> ApiResult<Value> {
    let zip = Zip::new(data);
    let presentation = zip
        .entry("ppt/presentation.xml")
        .ok_or_else(|| ApiError::new(415, "无法读取演示文稿（不是有效的 .pptx）"))?;
    let rels = zip
        .entry("ppt/_rels/presentation.xml.rels")
        .map(|bytes| pack::relationships(&bytes))
        .unwrap_or_default();

    let mut slides = slide_paths(&presentation, &rels);
    if slides.is_empty() {
        slides = scan_slides(&zip);
    }
    if slides.is_empty() {
        return Err(ApiError::new(415, "演示文稿中没有幻灯片"));
    }

    let mut warnings = Vec::new();
    if slides.len() > MAX_SLIDES {
        warnings.push(format!("幻灯片较多，仅显示前 {} 页", MAX_SLIDES));
        slides.truncate(MAX_SLIDES);
    }

    let (slide_w, slide_h) = slide_size(&presentation);
    let theme = zip
        .entry("ppt/theme/theme1.xml")
        .map(|bytes| theme_colors(&bytes))
        .unwrap_or_default();
    let mut image_budget = 0usize;
    let mut out = Vec::new();
    for (index, entry) in slides.iter().enumerate() {
        let Some(bytes) = zip.entry(entry) else { continue };
        let rel_entry = format!(
            "ppt/slides/_rels/{}.rels",
            entry.rsplit('/').next().unwrap_or("slide.xml")
        );
        let slide_rels = zip
            .entry(&rel_entry)
            .map(|bytes| pack::relationships(&bytes))
            .unwrap_or_default();
        let (layout, master) = resolve_placeholders(&zip, &slide_rels);
        let mut parser = SlideParser::new(
            &zip,
            &slide_rels,
            "ppt/slides",
            &mut image_budget,
            &theme,
            &layout,
            &master,
        );
        parser.run(&String::from_utf8_lossy(&bytes));
        let notes = notes_text(&zip, &slide_rels);
        out.push(json!({
            "n": index + 1,
            "title": parser.title,
            "blocks": parser.blocks,
            "notes": notes,
            "w": slide_w,
            "h": slide_h,
        }));
        for warning in parser.warnings {
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    if out.is_empty() {
        return Err(ApiError::new(415, "无法读取幻灯片内容"));
    }

    Ok(json!({
        "format": "pptx",
        "slides": out,
        "warnings": warnings,
    }))
}

fn notes_text(zip: &Zip, slide_rels: &HashMap<String, String>) -> String {
    let Some(target) = slide_rels
        .values()
        .find(|target| target.contains("notesSlide"))
    else {
        return String::new();
    };
    let entry = if target.starts_with('/') {
        target.trim_start_matches('/').to_string()
    } else {
        match resolve_entry("ppt/slides", target) {
            Some(path) => path,
            None => return String::new(),
        }
    };
    let Some(bytes) = zip.entry(&entry) else { return String::new() };
    let text = String::from_utf8_lossy(&bytes);
    let mut reader = Reader::from_str(&text);
    let mut buf = Vec::new();
    let mut out = String::new();
    let mut in_text = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "t" {
                    in_text = true;
                }
            }
            Ok(Event::Text(e)) => {
                if in_text {
                    out.push_str(&e.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::End(e)) => {
                let name = e.local_name().as_ref().to_string();
                if name == "t" {
                    in_text = false;
                } else if name == "p" && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out.trim().to_string()
}

/// A placeholder carried by a layout or master: type/idx plus its rectangle.
#[derive(Clone, Default)]
struct Placeholder {
    typ: String,
    idx: Option<u32>,
    rect: Option<(i64, i64, i64, i64)>,
}

fn slide_size(xml: &[u8]) -> (f64, f64) {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut buf = Vec::new();
    let mut out = (12192000.0 / EMU_PER_PX, 6858000.0 / EMU_PER_PX);
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "sldSz" {
                    let cx = attr(&e, "cx").and_then(|v| v.parse::<f64>().ok());
                    let cy = attr(&e, "cy").and_then(|v| v.parse::<f64>().ok());
                    if let (Some(cx), Some(cy)) = (cx, cy) {
                        if cx > 0.0 && cy > 0.0 {
                            out = (cx / EMU_PER_PX, cy / EMU_PER_PX);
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

/// Theme scheme colors by name (`dk1`, `lt1`, `accent1`, ...).
fn theme_colors(xml: &[u8]) -> HashMap<String, String> {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut buf = Vec::new();
    let mut out: HashMap<String, String> = HashMap::new();
    let mut slot = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "dk1" | "lt1" | "dk2" | "lt2" | "accent1" | "accent2" | "accent3"
                        | "accent4" | "accent5" | "accent6" | "hlink" | "folhlink"
                ) {
                    slot = name.clone();
                    continue;
                }
                if slot.is_empty() {
                    continue;
                }
                if name == "srgbclr" {
                    if let Some(value) = attr(&e, "val") {
                        out.insert(slot.clone(), format!("#{}", value));
                    }
                } else if name == "sysclr" {
                    if let Some(value) = attr(&e, "lastClr") {
                        out.insert(slot.clone(), format!("#{}", value));
                    }
                }
            }
            Ok(Event::End(e)) => {
                if e.local_name().as_ref().eq_ignore_ascii_case(&slot) {
                    slot.clear();
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    out
}

/// Read the placeholder rectangles of a slide layout and its master so that
/// placeholders which omit their own `a:xfrm` still land in the right spot.
fn resolve_placeholders(
    zip: &Zip,
    slide_rels: &HashMap<String, String>,
) -> (Vec<Placeholder>, Vec<Placeholder>) {
    let layout_path = slide_rels
        .values()
        .find(|target| target.contains("slideLayout"))
        .and_then(|target| resolve_entry("ppt/slides", target));
    let Some(layout_path) = layout_path else {
        return (Vec::new(), Vec::new());
    };
    let layout = zip
        .entry(&layout_path)
        .map(|bytes| placeholder_boxes(&bytes))
        .unwrap_or_default();
    let master_path = {
        let rel_entry = format!(
            "ppt/slideLayouts/_rels/{}.rels",
            layout_path.rsplit('/').next().unwrap_or("layout.xml")
        );
        zip.entry(&rel_entry)
            .map(|bytes| pack::relationships(&bytes))
            .unwrap_or_default()
            .values()
            .find(|target| target.contains("slideMaster"))
            .and_then(|target| resolve_entry("ppt/slideLayouts", target))
    };
    let master = master_path
        .and_then(|path| zip.entry(&path))
        .map(|bytes| placeholder_boxes(&bytes))
        .unwrap_or_default();
    (layout, master)
}

fn placeholder_boxes(xml: &[u8]) -> Vec<Placeholder> {
    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut buf = Vec::new();
    let mut out = Vec::new();
    let mut in_sp = 0usize;
    let mut current = Placeholder::default();
    let mut off = (0i64, 0i64);
    let mut ext = (0i64, 0i64);
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                let name = e.local_name().as_ref().to_string();
                match name.as_str() {
                    "sp" => {
                        in_sp += 1;
                        if in_sp == 1 {
                            current = Placeholder::default();
                            off = (0, 0);
                            ext = (0, 0);
                        }
                    }
                    "ph" if in_sp == 1 => {
                        current.typ = attr(&e, "type").unwrap_or_default();
                        current.idx = attr(&e, "idx").and_then(|v| v.parse::<u32>().ok());
                    }
                    "off" if in_sp == 1 => {
                        off = (
                            attr(&e, "x").and_then(|v| v.parse().ok()).unwrap_or(0),
                            attr(&e, "y").and_then(|v| v.parse().ok()).unwrap_or(0),
                        );
                    }
                    "ext" if in_sp == 1 => {
                        ext = (
                            attr(&e, "cx").and_then(|v| v.parse().ok()).unwrap_or(0),
                            attr(&e, "cy").and_then(|v| v.parse().ok()).unwrap_or(0),
                        );
                    }
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                if e.local_name().as_ref() == "sp" {
                    in_sp = in_sp.saturating_sub(1);
                    if in_sp == 0 {
                        if ext.0 > 0 && ext.1 > 0 {
                            current.rect = Some((off.0, off.1, ext.0, ext.1));
                        }
                        out.push(current.clone());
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

fn placeholder_rect(
    list: &[Placeholder],
    typ: &str,
    idx: Option<u32>,
) -> Option<(i64, i64, i64, i64)> {
    list.iter()
        .find(|item| {
            item.rect.is_some()
                && idx.is_some()
                && item.idx == idx
        })
        .and_then(|item| item.rect)
        .or_else(|| {
            list.iter()
                .find(|item| {
                    item.rect.is_some()
                        && item.idx.is_none()
                        && !typ.is_empty()
                        && item.typ == typ
                })
                .and_then(|item| item.rect)
        })
        .or_else(|| {
            let title = matches!(typ, "title" | "ctrTitle");
            list.iter()
                .find(|item| {
                    item.rect.is_some()
                        && ((title && matches!(item.typ.as_str(), "title" | "ctrTitle"))
                            || (!title && item.typ.is_empty() && item.idx.is_none()))
                })
                .and_then(|item| item.rect)
        })
}

/// `<p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst>`
fn slide_paths(xml: &[u8], rels: &HashMap<String, String>) -> Vec<String> {    let text = String::from_utf8_lossy(xml);
    let mut reader = Reader::from_str(&text);
    let mut out = Vec::new();
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                if e.local_name().as_ref() == "sldId" {
                    let rid = attr_q(&e, "r:id").unwrap_or_default();
                    if let Some(target) = rels.get(&rid) {
                        if let Some(path) = resolve_entry("ppt", target) {
                            out.push(path);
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

/// Fallback when presentation.xml has no usable id list: collect slide parts
/// and sort them by their numeric suffix.
fn scan_slides(zip: &Zip) -> Vec<String> {
    let mut slides: Vec<(u32, String)> = zip
        .names()
        .into_iter()
        .filter_map(|name| {
            let lower = name.to_ascii_lowercase();
            if !lower.starts_with("ppt/slides/slide") || !lower.ends_with(".xml") {
                return None;
            }
            let number = lower
                .trim_start_matches("ppt/slides/slide")
                .trim_end_matches(".xml")
                .parse::<u32>()
                .ok()?;
            Some((number, name))
        })
        .collect();
    slides.sort_by_key(|(number, _)| *number);
    slides.into_iter().map(|(_, name)| name).collect()
}

struct SlideParser<'z, 'a, 'b> {
    zip: &'a Zip<'z>,
    rels: &'b HashMap<String, String>,
    base: &'b str,
    image_budget: &'b mut usize,

    title: String,
    blocks: Vec<Value>,
    warnings: Vec<String>,

    in_sp: usize,
    ph_type: String,
    in_title_shape: bool,
    in_body_shape: bool,

    p_depth: usize,
    para_level: u8,
    para_level_set: bool,
    para_bullet: bool,
    para_runs: Vec<Value>,
    para_text: usize,
    text_total: usize,

    in_run: bool,
    run_text: String,
    run_bold: bool,
    run_italic: bool,
    run_underline: bool,
    run_strike: bool,
    in_text: bool,

    tbl_depth: usize,
    in_tr: bool,
    in_tc: bool,
    tbl_rows: Vec<Value>,
    tbl_row: Vec<String>,
    tbl_cell: String,

    in_pic: bool,
    blip: Option<String>,
    extent: (u64, u64),
    skip: usize,

    theme: &'b HashMap<String, String>,
    layout: &'b [Placeholder],
    master: &'b [Placeholder],
    ph_idx: Option<u32>,
    shape_off: (i64, i64),
    shape_ext: (i64, i64),
    has_geom: bool,
    in_frame: bool,
    in_rpr: bool,
    run_color: Option<String>,
    run_size: Option<f64>,
    para_align: String,
    shape_fill: Option<String>,
    shape_geom: String,
    shape_rot: f64,
    shadow: Option<(String, i64, i64, f64)>,
    in_shadow: bool,
    shape_id: usize,
    shape_block_mark: usize,
    groups: Vec<GroupXf>,
    in_grp_pr: bool,
}

/// `a:xfrm` of a group: the child coordinate space (`chOff`/`chExt`) mapped
/// onto the parent one (`off`/`ext`).
#[derive(Default, Clone, Copy)]
struct GroupXf {
    off: (i64, i64),
    ext: (i64, i64),
    ch_off: (i64, i64),
    ch_ext: (i64, i64),
    rot: f64,
}

fn angle_deg(e: &BytesStart) -> f64 {
    attr(e, "rot")
        .or_else(|| attr(e, "dir"))
        .and_then(|value| value.parse::<f64>().ok())
        .map(|value| value / 60000.0)
        .unwrap_or(0.0)
}

impl<'z, 'a, 'b> SlideParser<'z, 'a, 'b> {
    fn new(
        zip: &'a Zip<'z>,
        rels: &'b HashMap<String, String>,
        base: &'b str,
        image_budget: &'b mut usize,
        theme: &'b HashMap<String, String>,
        layout: &'b [Placeholder],
        master: &'b [Placeholder],
    ) -> Self {
        Self {
            zip,
            rels,
            base,
            image_budget,
            title: String::new(),
            blocks: Vec::new(),
            warnings: Vec::new(),
            in_sp: 0,
            ph_type: String::new(),
            in_title_shape: false,
            in_body_shape: false,
            p_depth: 0,
            para_level: 0,
            para_level_set: false,
            para_bullet: false,
            para_runs: Vec::new(),
            para_text: 0,
            text_total: 0,
            in_run: false,
            run_text: String::new(),
            run_bold: false,
            run_italic: false,
            run_underline: false,
            run_strike: false,
            in_text: false,
            tbl_depth: 0,
            in_tr: false,
            in_tc: false,
            tbl_rows: Vec::new(),
            tbl_row: Vec::new(),
            tbl_cell: String::new(),
            in_pic: false,
            blip: None,
            extent: (0, 0),
            skip: 0,
            theme,
            layout,
            master,
            ph_idx: None,
            shape_off: (0, 0),
            shape_ext: (0, 0),
            has_geom: false,
            in_frame: false,
            in_rpr: false,
            run_color: None,
            run_size: None,
            para_align: String::new(),
            shape_fill: None,
            shape_geom: String::new(),
            shape_rot: 0.0,
            shadow: None,
            in_shadow: false,
            shape_id: 0,
            shape_block_mark: 0,
            groups: Vec::new(),
            in_grp_pr: false,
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
                    if self.in_text && self.skip == 0 {
                        let text = e.xml_content(XmlVersion::Implicit1_0);
                        self.push_text(&text);
                    }
                }
                Ok(Event::GeneralRef(e)) => {
                    if self.in_text && self.skip == 0 {
                        let mut text = String::new();
                        crate::pack::push_ref(&mut text, &e);
                        self.push_text(&text);
                    }
                }
                Ok(Event::Eof) => break,
                Err(_) => {
                    self.warnings.push("幻灯片包含无法解析的内容".to_string());
                    break;
                }
                _ => {}
            }
            buf.clear();
        }
        if self.p_depth > 0 {
            self.p_depth = 0;
            self.finish_para();
        }
    }

    fn start(&mut self, name: &str, e: &BytesStart) {
        match name {
            "grpSp" => {
                self.groups.push(GroupXf::default());
                self.in_grp_pr = false;
            }
            "grpSpPr" => self.in_grp_pr = true,
            "off" if self.in_grp_pr => {
                if let Some(group) = self.groups.last_mut() {
                    group.off = (
                        attr(e, "x").and_then(|v| v.parse().ok()).unwrap_or(0),
                        attr(e, "y").and_then(|v| v.parse().ok()).unwrap_or(0),
                    );
                }
            }
            "ext" if self.in_grp_pr => {
                if let Some(group) = self.groups.last_mut() {
                    group.ext = (
                        attr(e, "cx").and_then(|v| v.parse().ok()).unwrap_or(0),
                        attr(e, "cy").and_then(|v| v.parse().ok()).unwrap_or(0),
                    );
                }
            }
            "chOff" if self.in_grp_pr => {
                if let Some(group) = self.groups.last_mut() {
                    group.ch_off = (
                        attr(e, "x").and_then(|v| v.parse().ok()).unwrap_or(0),
                        attr(e, "y").and_then(|v| v.parse().ok()).unwrap_or(0),
                    );
                }
            }
            "chExt" if self.in_grp_pr => {
                if let Some(group) = self.groups.last_mut() {
                    group.ch_ext = (
                        attr(e, "cx").and_then(|v| v.parse().ok()).unwrap_or(0),
                        attr(e, "cy").and_then(|v| v.parse().ok()).unwrap_or(0),
                    );
                }
            }
            "sp" => {
                self.in_sp += 1;
                if self.in_sp == 1 {
                    self.ph_type.clear();
                    self.ph_idx = None;
                    self.in_title_shape = false;
                    self.in_body_shape = false;
                    self.shape_off = (0, 0);
                    self.shape_ext = (0, 0);
                    self.has_geom = false;
                    self.shape_fill = None;
                    self.shape_geom.clear();
                    self.shape_rot = 0.0;
                    self.shadow = None;
                    self.shape_id += 1;
                    self.shape_block_mark = self.blocks.len();
                }
            }
            "graphicFrame" => {
                self.in_frame = true;
                self.shape_off = (0, 0);
                self.shape_ext = (0, 0);
                self.has_geom = false;
                self.shape_id += 1;
            }
            "xfrm" if self.in_grp_pr => {
                if let Some(group) = self.groups.last_mut() {
                    group.rot = angle_deg(e);
                }
            }
            "xfrm" if self.in_sp > 0 => self.shape_rot = angle_deg(e),
            "off" if self.in_sp > 0 || self.in_frame || self.in_pic => {
                self.shape_off = (
                    attr(e, "x").and_then(|v| v.parse().ok()).unwrap_or(0),
                    attr(e, "y").and_then(|v| v.parse().ok()).unwrap_or(0),
                );
            }
            "ext" if (self.in_sp > 0 || self.in_frame) && !self.in_pic => {
                self.shape_ext = (
                    attr(e, "cx").and_then(|v| v.parse().ok()).unwrap_or(0),
                    attr(e, "cy").and_then(|v| v.parse().ok()).unwrap_or(0),
                );
                if self.shape_ext.0 > 0 && self.shape_ext.1 > 0 {
                    self.has_geom = true;
                }
            }
            "prstGeom" => {
                if self.in_sp > 0 {
                    self.shape_geom = attr(e, "prst").unwrap_or_default();
                }
            }
            "rPr" | "defRPr" => {
                self.in_rpr = true;
                self.run_size = attr(e, "sz")
                    .and_then(|v| v.parse::<f64>().ok())
                    .map(|v| v / 100.0);
            }
            "outerShdw" => {
                self.in_shadow = true;
                self.shadow = Some((
                    "#000000".to_string(),
                    attr(e, "blurRad").and_then(|v| v.parse().ok()).unwrap_or(0),
                    attr(e, "dist").and_then(|v| v.parse().ok()).unwrap_or(0),
                    angle_deg(e),
                ));
            }
            "solidFill" => {}
            "srgbClr" | "schemeClr" => {
                let color = attr(e, "val").map(|value| self.resolve_color(&value));
                if let Some(color) = color {
                    if self.in_shadow {
                        if let Some(shadow) = self.shadow.as_mut() {
                            shadow.0 = color;
                        }
                    } else if self.in_rpr {
                        self.run_color = Some(color);
                    } else if self.in_sp > 0 && self.shape_fill.is_none() {
                        self.shape_fill = Some(color);
                    }
                }
            }
            "ph" => {
                if self.in_sp > 0 {
                    self.ph_type = attr(e, "type").unwrap_or_default();
                    self.ph_idx = attr(e, "idx").and_then(|v| v.parse::<u32>().ok());
                    self.in_title_shape = matches!(self.ph_type.as_str(), "title" | "ctrTitle");
                    // Bullets come from the slide layout, not from each
                    // paragraph, so body placeholders imply bullet lists.
                    // A typeless `idx` placeholder is a content placeholder.
                    self.in_body_shape = matches!(self.ph_type.as_str(), "body" | "obj")
                        || (self.ph_type.is_empty() && self.ph_idx.is_some());
                }
            }
            "p" => {
                if self.skip == 0 {
                    self.p_depth += 1;
                    if self.p_depth == 1 {
                        self.para_level = 0;
                        self.para_level_set = false;
                        self.para_bullet = self.in_body_shape;
                        self.para_runs.clear();
                        self.para_text = 0;
                    }
                }
            }
            "pPr" => {
                if self.p_depth > 0 {
                    if let Some(level) = attr(e, "lvl").and_then(|value| value.parse::<u8>().ok()) {
                        self.para_level = level.min(8);
                        self.para_level_set = true;
                    }
                    if let Some(align) = attr(e, "algn") {
                        self.para_align = align;
                    }
                }
            }
            "buChar" | "buAutoNum" => {
                if self.p_depth > 0 {
                    self.para_bullet = true;
                }
            }
            "buNone" => {
                if self.p_depth > 0 {
                    self.para_bullet = false;
                }
            }
            "r" => {
                self.in_run = true;
                self.run_text.clear();
                self.run_bold = false;
                self.run_italic = false;
                self.run_underline = false;
                self.run_strike = false;
            }
            "rPr" => {
                if self.in_run {
                    self.run_bold = attr(e, "b").map(|v| v == "1").unwrap_or(false);
                    self.run_italic = attr(e, "i").map(|v| v == "1").unwrap_or(false);
                    self.run_underline = attr(e, "u")
                        .map(|v| !matches!(v.as_str(), "none" | "0"))
                        .unwrap_or(false);
                    self.run_strike = attr(e, "strike")
                        .map(|v| !matches!(v.as_str(), "noStrike" | "0"))
                        .unwrap_or(false);
                }
            }
            "t" => {
                if self.skip == 0 {
                    self.in_text = true;
                }
            }
            "br" => self.push_text("\n"),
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
                }
            }
            "tc" => {
                if self.tbl_depth == 1 {
                    self.in_tc = true;
                    self.tbl_cell.clear();
                }
            }
            "pic" => {
                self.in_pic = true;
                self.blip = None;
                self.extent = (0, 0);
                self.shape_off = (0, 0);
                self.shape_id += 1;
            }
            "blip" => {
                if self.in_pic {
                    self.blip = attr(e, "embed").or_else(|| attr(e, "link"));
                }
            }
            "ext" => {
                if self.in_pic {
                    self.extent = (
                        attr(e, "cx").and_then(|v| v.parse().ok()).unwrap_or(0),
                        attr(e, "cy").and_then(|v| v.parse().ok()).unwrap_or(0),
                    );
                }
            }
            "script" | "style" => self.skip += 1,
            _ => {}
        }
    }

    fn end(&mut self, name: &str) {
        match name {
            "sp" => {
                self.in_sp = self.in_sp.saturating_sub(1);
                // A shape with only a fill (arrows, bars, cards without text)
                // still needs a block so the canvas can paint it.
                if self.in_sp == 0
                    && self.has_geom
                    && self.blocks.len() == self.shape_block_mark
                {
                    if let Some(fill) = self.shape_fill.clone() {
                        let mut block = json!({ "t": "shape", "fill": fill });
                        self.attach_geom(&mut block);
                        self.push_block(block);
                    }
                }
            }
            "grpSpPr" => self.in_grp_pr = false,
            "grpSp" => {
                self.groups.pop();
                self.in_grp_pr = false;
            }
            "p" => {
                if self.p_depth == 1 {
                    self.finish_para();
                }
                self.p_depth = self.p_depth.saturating_sub(1);
            }
            "r" => self.finish_run(),
            "rPr" | "defRPr" => self.in_rpr = false,
            "t" => self.in_text = false,
            "tr" => {
                if self.tbl_depth == 1 {
                    self.in_tr = false;
                    self.tbl_rows.push(json!({
                        "header": self.tbl_rows.is_empty(),
                        "cells": std::mem::take(&mut self.tbl_row),
                    }));
                }
            }
            "tc" => {
                if self.tbl_depth == 1 {
                    self.in_tc = false;
                    self.tbl_row.push(self.tbl_cell.trim().to_string());
                    self.tbl_cell.clear();
                }
            }
            "tbl" => {
                if self.tbl_depth == 1 && !self.tbl_rows.is_empty() {
                    let rows = std::mem::take(&mut self.tbl_rows);
                    let mut block = json!({ "t": "table", "rows": rows });
                    self.attach_geom(&mut block);
                    self.push_block(block);
                }
                self.tbl_depth = self.tbl_depth.saturating_sub(1);
            }
            "pic" => {
                if self.in_pic {
                    self.in_pic = false;
                    if let Some(rid) = self.blip.take() {
                        self.push_image(&rid);
                    }
                }
            }
            "graphicFrame" => self.in_frame = false,
            "outerShdw" => self.in_shadow = false,
            "script" | "style" => self.skip = self.skip.saturating_sub(1),
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if self.text_total >= MAX_TEXT {
            return;
        }
        self.text_total += text.len();
        if self.in_tc {
            self.tbl_cell.push_str(text);
        } else if self.in_run {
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
        let text = std::mem::take(&mut self.run_text);
        if self.in_title_shape {
            if !self.title.is_empty() {
                self.title.push(' ');
            }
            self.title.push_str(text.trim());
        }
        self.para_text += text.len();
        let mut run = json!({ "text": text });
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
        if let Some(color) = &self.run_color {
            map.insert("color".to_string(), json!(color));
        }
        if let Some(size) = self.run_size {
            map.insert("sz".to_string(), json!(size));
        }
        self.para_runs.push(run);
    }

    fn finish_para(&mut self) {
        self.finish_run();
        let runs = std::mem::take(&mut self.para_runs);
        self.para_text = 0;
        let text: String = runs
            .iter()
            .filter_map(|run| run.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
        if text.trim().is_empty() {
            return;
        }
        if self.in_title_shape && self.title.is_empty() {
            self.title = text.trim().to_string();
        }
        let is_bullet = self.para_bullet || self.para_level_set;
        let mut block = json!({ "t": if is_bullet { "li" } else { "p" }, "runs": runs });
        {
            let map = block.as_object_mut().expect("block is an object");
            if is_bullet {
                map.insert("level".to_string(), json!(self.para_level));
            }
            if self.in_title_shape {
                map.insert("role".to_string(), json!("title"));
            }
            if !self.para_align.is_empty() {
                map.insert("align".to_string(), json!(self.para_align));
            }
            if let Some(fill) = &self.shape_fill {
                map.insert("fill".to_string(), json!(fill));
            }
        }
        self.attach_geom(&mut block);
        self.para_align.clear();
        self.push_block(block);
    }

    fn resolve_color(&self, value: &str) -> String {
        let key = value.to_ascii_lowercase();
        let key = match key.as_str() {
            "tx1" => "dk1",
            "bg1" => "lt1",
            "tx2" => "dk2",
            "bg2" => "lt2",
            other => other,
        };
        if let Some(color) = self.theme.get(key) {
            return color.clone();
        }
        if key.len() == 6 && key.chars().all(|c| c.is_ascii_hexdigit()) {
            return format!("#{}", key.to_ascii_uppercase());
        }
        String::new()
    }

    /// Map a child-space rectangle through the open groups, innermost first.
    fn slide_rect(&self, x: i64, y: i64, cx: i64, cy: i64) -> (i64, i64, i64, i64, f64) {
        let (mut x, mut y) = (x as f64, y as f64);
        let (mut cx, mut cy) = (cx as f64, cy as f64);
        let mut rot = self.shape_rot;
        for group in self.groups.iter().rev() {
            let scale_x = if group.ch_ext.0 > 0 {
                group.ext.0 as f64 / group.ch_ext.0 as f64
            } else {
                1.0
            };
            let scale_y = if group.ch_ext.1 > 0 {
                group.ext.1 as f64 / group.ch_ext.1 as f64
            } else {
                1.0
            };
            x = group.off.0 as f64 + (x - group.ch_off.0 as f64) * scale_x;
            y = group.off.1 as f64 + (y - group.ch_off.1 as f64) * scale_y;
            cx *= scale_x;
            cy *= scale_y;
            if group.rot != 0.0 {
                let gx = group.off.0 as f64 + group.ext.0 as f64 / 2.0;
                let gy = group.off.1 as f64 + group.ext.1 as f64 / 2.0;
                let angle = group.rot.to_radians();
                let dx = x + cx / 2.0 - gx;
                let dy = y + cy / 2.0 - gy;
                x = gx + dx * angle.cos() - dy * angle.sin() - cx / 2.0;
                y = gy + dx * angle.sin() + dy * angle.cos() - cy / 2.0;
                rot += group.rot;
            }
        }
        (
            x.round() as i64,
            y.round() as i64,
            cx.round() as i64,
            cy.round() as i64,
            rot,
        )
    }

    /// Put the shape rectangle on a block. Placeholders often inherit it from
    /// the layout or the master.
    fn attach_geom(&self, block: &mut Value) {
        let rect = if self.has_geom && self.shape_ext.0 > 0 && self.shape_ext.1 > 0 {
            Some(self.slide_rect(
                self.shape_off.0,
                self.shape_off.1,
                self.shape_ext.0,
                self.shape_ext.1,
            ))
        } else {
            placeholder_rect(self.layout, &self.ph_type, self.ph_idx)
                .or_else(|| placeholder_rect(self.master, &self.ph_type, self.ph_idx))
                .map(|(x, y, cx, cy)| (x, y, cx, cy, 0.0))
        };
        let Some((x, y, cx, cy, rot)) = rect else { return };
        let map = block.as_object_mut().expect("block is an object");
        map.insert("x".to_string(), json!((x as f64 / EMU_PER_PX).round() as i64));
        map.insert("y".to_string(), json!((y as f64 / EMU_PER_PX).round() as i64));
        map.insert("w".to_string(), json!((cx as f64 / EMU_PER_PX).round() as i64));
        map.insert("h".to_string(), json!((cy as f64 / EMU_PER_PX).round() as i64));
        map.insert("s".to_string(), json!(self.shape_id));
        if !self.shape_geom.is_empty() {
            map.insert("g".to_string(), json!(self.shape_geom));
        }
        if rot.abs() > 0.01 {
            map.insert("r".to_string(), json!((rot * 100.0).round() / 100.0));
        }
        if let Some((color, blur, dist, dir)) = &self.shadow {
            map.insert(
                "shd".to_string(),
                json!([
                    color,
                    (*blur as f64 / EMU_PER_PX).round() as i64,
                    (*dist as f64 / EMU_PER_PX).round() as i64,
                    (dir * 100.0).round() / 100.0
                ]),
            );
        }
    }

    fn push_block(&mut self, block: Value) {
        if self.blocks.len() >= MAX_BLOCKS {
            return;
        }
        self.blocks.push(block);
    }

    fn push_image(&mut self, rid: &str) {
        let Some(target) = self.rels.get(rid) else { return };
        let entry = if target.starts_with('/') {
            target.trim_start_matches('/').to_string()
        } else {
            match resolve_entry(self.base, target) {
                Some(path) => path,
                None => return,
            }
        };
        let Some(bytes) = self.zip.entry(&entry) else { return };
        if bytes.len() > MAX_IMAGE {
            self.warnings
                .push(format!("图片超过 {} MB，已跳过", MAX_IMAGE / 1024 / 1024));
            return;
        }
        if *self.image_budget + bytes.len() > MAX_IMAGES_TOTAL {
            self.warnings.push("图片总量过大，后面的图片已省略".to_string());
            return;
        }
        let Some(mime) = image_mime(&entry) else { return };
        *self.image_budget += bytes.len();
        let mut block = json!({
            "t": "img",
            "src": format!("data:{};base64,{}", mime, base64(&bytes)),
        });
        if self.extent.0 > 0 && self.extent.1 > 0 {
            let (_, _, w, h, _) = self.slide_rect(0, 0, self.extent.0 as i64, self.extent.1 as i64);
            let map = block.as_object_mut().expect("image is an object");
            map.insert("w".to_string(), json!((w as f64 / EMU_PER_PX).round() as u64));
            map.insert("h".to_string(), json!((h as f64 / EMU_PER_PX).round() as u64));
        }
        if self.shape_ext.0 > 0 || self.extent.0 > 0 {
            let (x, y, _, _, rot) = self.slide_rect(self.shape_off.0, self.shape_off.1, 0, 0);
            let map = block.as_object_mut().expect("image is an object");
            map.insert("x".to_string(), json!((x as f64 / EMU_PER_PX).round() as i64));
            map.insert("y".to_string(), json!((y as f64 / EMU_PER_PX).round() as i64));
            map.insert("s".to_string(), json!(self.shape_id));
            if rot.abs() > 0.01 {
                map.insert("r".to_string(), json!((rot * 100.0).round() / 100.0));
            }
        }
        self.push_block(block);
    }
}
