//! Import of Mathcad 15 worksheets (`.xmcd`, XML) into xmath worksheets.
//!
//! The importer is deliberately forgiving: anything it cannot translate is
//! kept as a text region (with a best-effort textual rendering) and reported
//! in [`ImportResult::warnings`]. It never panics on malformed input.

use crate::ast::{BinOp, Expr, PStmt, Stmt, SymOp, Target, UnOp};
use crate::parser::{parse_expr, parse_statement};
use crate::units::{self, Dim};
use crate::worksheet::{Paper, PlotKind, Region, RegionKind, TextFont, TextStyle, Worksheet};
use base64::Engine;
use roxmltree::{Document, Node};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;

/// Result of an import: the worksheet and everything that was lost or approximated.
#[derive(Debug, Clone)]
pub struct ImportResult {
    pub worksheet: Worksheet,
    pub warnings: Vec<String>,
    /// Results Mathcad saved in the file, by region id (see [`Expected`]).
    pub expected: HashMap<u64, Expected>,
}

/// A result stored by Mathcad inside an `ml:eval` (`<result>`).
#[derive(Debug, Clone, PartialEq)]
pub enum Expected {
    /// The numeric (or string) value, in SI units.
    Value(ExpectedValue),
    /// Mathcad showed an error for the region.
    Error(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExpectedValue {
    pub rows: usize,
    pub cols: usize,
    /// Row-major elements `(re, im)` already multiplied by the unit factor (SI).
    pub data: Vec<(f64, f64)>,
    /// Dimension of the unit (all elements share it).
    pub dim: Dim,
    /// A string result.
    pub text: Option<String>,
    /// Elements of a table of strings, row-major.
    pub texts: Vec<String>,
    /// The number is expressed in the region's display unit (`<ml:unitOverride>`) rather than in
    /// SI units: `Filesize*s = kB` stores the 7.91 of "7.91 kB", not 8092 bytes.
    pub display_unit: bool,
    /// Set when the unit is not known to xmath, so the value cannot be compared.
    pub unknown_unit: Option<String>,
}

/// Mathcad coordinates are points; convert to 96 dpi pixels.
const SCALE: f32 = 96.0 / 72.0;

/// Upper bound for decompressed binary items (plots, pictures).
const MAX_ITEM: u64 = 64 * 1024 * 1024;

const PROVENANCE_NS: &str = "http://schemas.mathsoft.com/provenance10";

type R<T> = Result<T, String>;

/// Imports a worksheet from `.xmcd` XML text.
pub fn import_xmcd(xml: &str) -> Result<ImportResult, String> {
    let xml = xml.trim_start_matches('\u{feff}');
    let doc = Document::parse(xml).map_err(|e| format!("некорректный XML: {e}"))?;
    let root = doc.root_element();
    if lname(root) != "worksheet" {
        return Err(format!("корневой элемент <{}> не является <worksheet>", lname(root)));
    }
    let mut cx = Cx {
        warnings: Vec::new(),
        label: String::new(),
        items: HashMap::new(),
        styles: HashMap::new(),
        used: HashSet::new(),
        tables: Vec::new(),
        regions: Vec::new(),
        expected: HashMap::new(),
    };
    let mut ws = Worksheet::default();
    let mut origin: Option<i64> = None;

    if let Some(settings) = child(root, "settings") {
        if let Some(v) = find_setting(settings, &["arrayorigin", "origin"])
            .or_else(|| find_setting_attr(settings, &["array-origin", "arrayorigin", "origin"]))
        {
            origin = v.trim().parse::<f64>().ok().map(|x| x as i64);
        }
        if let Some(p) = find_setting(settings, &["displayedprecision", "decimalplaces", "precision"])
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            if p <= 20 {
                ws.format.precision = p;
            }
        }
        if let Some(t) = find_setting(settings, &["exponentialthreshold", "exponentthreshold"])
            .and_then(|v| v.trim().parse::<i32>().ok())
        {
            ws.format.exp_threshold = t;
        }
        read_text_styles(&mut cx, settings);
        // attributes written by Mathcad 15 and by xmath's own exporter
        if let Some(g) = settings.descendants().find(|n| n.is_element() && lname(*n) == "general") {
            if let Some(p) = g.attribute("precision").and_then(|v| v.trim().parse::<usize>().ok()).filter(|p| *p <= 20) {
                ws.format.precision = p;
            }
            if let Some(t) = g.attribute("exponential-threshold").and_then(|v| v.trim().parse::<i32>().ok()) {
                ws.format.exp_threshold = t;
            }
            if let Some(t) = g.attribute("zero-threshold").and_then(|v| v.trim().parse::<i32>().ok()) {
                ws.format.zero_threshold = t;
            }
        }
        if let Some(pm) = settings.descendants().find(|n| n.is_element() && lname(*n) == "pageModel") {
            read_page_model(&mut ws, pm);
        }
    }

    // xmath's own worksheet settings (exact values that Mathcad's settings cannot hold)
    if let Some(saved) = xmath_comment(root, "worksheet").and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok()) {
        if let Some(f) = saved.get("format").and_then(|v| serde_json::from_value(v.clone()).ok()) {
            ws.format = f;
        }
        if let Some(pd) = saved.get("plot_defaults").and_then(|v| serde_json::from_value(v.clone()).ok()) {
            ws.plot_defaults = pd;
        }
        if let Some(pg) = saved.get("page").and_then(|v| serde_json::from_value(v.clone()).ok()) {
            ws.page = pg;
        }
    }

    if let Some(bc) = child(root, "binaryContent") {
        for it in kids(bc) {
            if lname(it) == "item" {
                if let Some(id) = it.attribute("item-id") {
                    let gz = it.attribute("content-encoding").map_or(false, |e| e.trim().eq_ignore_ascii_case("gzip"));
                    let text: String = it.text().unwrap_or("").chars().filter(|c| !c.is_whitespace()).collect();
                    cx.items.insert(id.trim().to_string(), (text, gz));
                }
            }
        }
    }

    if let Some(regions) = child(root, "regions") {
        for reg in kids(regions) {
            import_region(&mut cx, reg);
        }
    }

    ws.regions = std::mem::take(&mut cx.regions);
    // data tables feed the worksheet's math: their values become global definitions, so every
    // region sees them regardless of where the component sits on the page
    for (name, table) in std::mem::take(&mut cx.tables) {
        if let Some(lit) = crate::component::literal(&table) {
            let id = ws.next_id();
            ws.regions.push(Region::new(id, 20.0, 20.0, RegionKind::Math { source: format!("{name} ≡ {lit}") }));
        }
    }
    if let Some(o) = origin.filter(|&o| o != 0) {
        let top = ws.regions.iter().map(|r| r.y).fold(0.0f32, f32::min);
        let id = cx.used.iter().max().map_or(1, |m| m + 1);
        ws.regions.push(Region::new(id, 20.0, top - 30.0, RegionKind::Math { source: format!("ORIGIN ≡ {o}") }));
    }
    Ok(ImportResult { worksheet: ws, warnings: cx.warnings, expected: cx.expected })
}

/// Reads and imports a `.xmcd` file.
pub fn import_xmcd_file(path: impl AsRef<Path>) -> Result<ImportResult, String> {
    let path = path.as_ref();
    let bytes = std::fs::read(path).map_err(|e| format!("не удалось прочитать {}: {e}", path.display()))?;
    import_xmcd(&String::from_utf8_lossy(&bytes))
}

struct Cx {
    warnings: Vec<String>,
    label: String,
    /// `binaryContent` items: (base64 text, gzip-compressed).
    items: HashMap<String, (String, bool)>,
    /// Paragraph styles from the worksheet settings.
    styles: HashMap<String, TextStyle>,
    used: HashSet<u64>,
    /// Data-table values found in `<component>` payloads: (output name, values).
    tables: Vec<(String, crate::component::Table)>,
    regions: Vec<Region>,
    expected: HashMap<u64, Expected>,
}

impl Cx {
    fn warn(&mut self, msg: impl AsRef<str>) {
        self.warnings.push(format!("{}: {}", self.label, msg.as_ref()));
    }

    /// Decoded (and decompressed) bytes of a `binaryContent` item.
    fn item_bytes(&self, id: &str) -> Option<Vec<u8>> {
        let (text, gz) = self.items.get(id.trim())?;
        let raw = base64::engine::general_purpose::STANDARD.decode(text.as_bytes()).ok()?;
        if *gz {
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(raw.as_slice()).take(MAX_ITEM).read_to_end(&mut out).ok()?;
            Some(out)
        } else {
            Some(raw)
        }
    }

    /// The picture of a region: the payload of a `<png>`/`<jpeg>`/`<gif>`/`<bmp>` region (that is
    /// the image itself), else the picture Mathcad rendered next to the region.
    fn picture(&self, reg: Node) -> Option<String> {
        for c in reg.children().filter(|c| c.is_element()) {
            if matches!(lname(c), "png" | "jpeg" | "jpg" | "gif" | "bmp") {
                let bytes = c.attribute("item-idref").and_then(|id| self.item_bytes(id));
                if let Some(bytes) = bytes {
                    let known = bytes.starts_with(&[0x89, b'P', b'N', b'G'])
                        || bytes.starts_with(&[0xff, 0xd8])
                        || bytes.starts_with(b"GIF8")
                        || bytes.starts_with(b"BM");
                    if known {
                        return Some(base64::engine::general_purpose::STANDARD.encode(bytes));
                    }
                }
            }
        }
        self.rendering(reg)
    }

    /// The picture Mathcad rendered for a region (`<rendering item-idref>`), as base64 PNG/JPEG.
    fn rendering(&self, reg: Node) -> Option<String> {
        let r = child(reg, "rendering")?;
        let bytes = self.item_bytes(r.attribute("item-idref")?)?;
        let is_png = bytes.starts_with(&[0x89, b'P', b'N', b'G']);
        let is_jpeg = bytes.starts_with(&[0xff, 0xd8]);
        (is_png || is_jpeg).then(|| base64::engine::general_purpose::STANDARD.encode(bytes))
    }
}

// ---------------------------------------------------------------- XML helpers

fn lname<'a>(n: Node<'a, '_>) -> &'a str {
    n.tag_name().name()
}

/// Element children. Provenance wrappers (`ml:provenance`: reference
/// bookkeeping followed by the real math element) are looked through.
fn kids<'a, 'i>(n: Node<'a, 'i>) -> Vec<Node<'a, 'i>> {
    let mut out = Vec::new();
    for c in n.children().filter(|c| c.is_element()) {
        push_unwrapped(c, &mut out, 0);
    }
    out
}

fn push_unwrapped<'a, 'i>(c: Node<'a, 'i>, out: &mut Vec<Node<'a, 'i>>, depth: usize) {
    if lname(c) == "provenance" && depth < 64 {
        for k in c.children().filter(|k| k.is_element()) {
            if k.tag_name().namespace() != Some(PROVENANCE_NS) {
                push_unwrapped(k, out, depth + 1);
            }
        }
    } else {
        out.push(c);
    }
}

fn child<'a, 'i>(n: Node<'a, 'i>, name: &str) -> Option<Node<'a, 'i>> {
    n.children().find(|c| c.is_element() && lname(*c) == name)
}

fn num_attr(n: Node, name: &str) -> Option<f32> {
    n.attribute(name).and_then(|s| s.trim().parse::<f32>().ok()).filter(|v| v.is_finite())
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

/// A setting stored as an attribute of a settings element, as Mathcad 15 writes
/// `<builtInVariables array-origin="1" .../>`.
fn find_setting_attr(settings: Node, names: &[&str]) -> Option<String> {
    settings.descendants().filter(|n| n.is_element()).find_map(|n| {
        n.attributes()
            .find(|a| names.contains(&norm(a.name()).as_str()) && !a.value().trim().is_empty())
            .map(|a| a.value().to_string())
    })
}

fn find_setting(settings: Node, names: &[&str]) -> Option<String> {
    settings
        .descendants()
        .filter(|n| n.is_element())
        .find(|n| names.contains(&norm(lname(*n)).as_str()) && n.text().map_or(false, |t| !t.trim().is_empty()))
        .and_then(|n| n.text().map(|t| t.to_string()))
}

fn is_math_ns(n: Node) -> bool {
    n.tag_name().namespace().map_or(false, |u| u.contains("/math"))
}

fn is_true(v: Option<&str>) -> bool {
    matches!(v.map(|s| s.trim().to_lowercase()).as_deref(), Some("true") | Some("1") | Some("yes"))
}

// ------------------------------------------------------------------- regions

/// The JSON of an `<!--xmath:name {json}-->` comment among the children of `n`.
fn xmath_comment(n: Node, name: &str) -> Option<String> {
    let prefix = format!("xmath:{name} ");
    n.children().filter(|c| c.is_comment()).find_map(|c| c.text()?.strip_prefix(prefix.as_str()).map(|j| j.to_string()))
}

/// Whether a plot saved in xmath's comment still describes what Mathcad's own plot item says:
/// an X-Y plot whose expressions or limits changed was edited in Mathcad, and the comment is stale.
fn saved_plot_is_current(saved: &RegionKind, decoded: &RegionKind) -> bool {
    if let (
        RegionKind::Plot3d { kind, expr, width, height, view, mathcad_format, .. },
        RegionKind::Plot3d { kind: dk, expr: de, width: dw, height: dh, mathcad_format: Some(raw), .. },
    ) = (saved, decoded) {
        // A Mathcad edit (including resizing or rotating) takes precedence over
        // the old comment. Coordinates in the region XML are rounded to 0.001 pt.
        let args = crate::xmcd_3d::inputs(*kind, expr, mathcad_format.is_some())
            .filter(|args| crate::xmcd_plot_write::ComponentInput::new(args).is_some()).unwrap_or_default();
        return kind == dk && (width - dw).abs() < 0.001 && (height - dh).abs() < 0.001
            && Some(args) == crate::xmcd_3d::inputs(*dk, de, true)
            && base64::engine::general_purpose::STANDARD.encode(crate::xmcd_3d::format(*kind, *view, *width, *height, mathcad_format.as_deref())) == *raw;
    }
    let (
        RegionKind::Plot { x: sx, y: sy, xs: sxs, x_min: a0, x_max: a1, y_min: a2, y_max: a3, kind: sk, .. },
        RegionKind::Plot { x: dx, y: dy, xs: dxs, x_min: b0, x_max: b1, y_min: b2, y_max: b3, kind: dk, .. },
    ) = (saved, decoded)
    else {
        // a saved text region is current while the text is the same
        if let (RegionKind::Text { text: a, .. }, RegionKind::Text { text: b, .. }) = (saved, decoded) {
            let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
            return words(a) == words(b);
        }
        return true;
    };
    if *sk != PlotKind::Xy || *dk != PlotKind::Xy {
        return true;
    }
    let norm = |s: &str| crate::parser::parse_expr(s).map(|e| e.to_string()).unwrap_or_else(|_| s.trim().to_string());
    let xs_of = |x: &String, xs: &Vec<String>| -> Vec<String> {
        if xs.is_empty() {
            if x.trim().is_empty() { vec![] } else { vec![norm(x)] }
        } else {
            xs.iter().map(|s| norm(s)).collect()
        }
    };
    let ys_of = |y: &Vec<String>| -> Vec<String> { y.iter().filter(|s| !s.trim().is_empty()).map(|s| norm(s)).collect() };
    xs_of(sx, sxs) == xs_of(dx, dxs) && ys_of(sy) == ys_of(dy) && (a0, a1, a2, a3) == (b0, b1, b2, b3)
}

/// Imports one `<region>`; an `<area>` contributes the regions nested in it.
fn import_region(cx: &mut Cx, reg: Node) {
    if lname(reg) != "region" {
        return;
    }
    let Some(body) = kids(reg).into_iter().find(|k| lname(*k) != "rendering") else {
        cx.label = format!("область {}", reg.attribute("region-id").unwrap_or("?"));
        cx.warn("пустая область пропущена");
        return;
    };
    match lname(body) {
        "area" => {
            for r in kids(body) {
                import_region(cx, r);
            }
            return;
        }
        "pageBreak" => return,
        _ => {}
    }
    let id = reg
        .attribute("region-id")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|i| !cx.used.contains(i))
        .unwrap_or_else(|| cx.used.iter().max().map_or(1, |m| m + 1));
    cx.used.insert(id);
    cx.label = format!("область {id}");
    let left = num_attr(reg, "left").unwrap_or(0.0);
    let top = num_attr(reg, "top").unwrap_or(0.0);
    let x = left * SCALE;
    let y = top * SCALE;
    let anchor = match (num_attr(reg, "align-x"), num_attr(reg, "align-y")) {
        (Some(ax), Some(ay)) => [(ax - left) * SCALE, (ay - top) * SCALE],
        _ => [0.0, 0.0],
    };
    let raw_w = num_attr(reg, "width").map(|w| w * SCALE);
    let raw_h = num_attr(reg, "height").map(|h| h * SCALE);
    let w = raw_w.map(|w| w.max(40.0));
    let h = raw_h.map(|h| h.max(40.0));
    if lname(body) == "math" {
        if let Some(e) = extract_expected(body) {
            cx.expected.insert(id, e);
        }
    }
    let mut kind = convert_region(cx, reg, body, w, h, (raw_w, raw_h));
    // what xmath itself wrote next to the region wins, unless the region was edited since
    if let Some(saved) = xmath_comment(reg, "region").and_then(|j| serde_json::from_str::<RegionKind>(&j).ok()) {
        let native_3d = lname(body) == "component" && crate::xmcd_3d::is_plot(body);
        if (!native_3d || matches!((&saved, &kind), (RegionKind::Plot3d { .. }, RegionKind::Plot3d { .. })))
            && saved_plot_is_current(&saved, &kind) {
            kind = saved;
        }
    }
    cx.regions.push(Region { id, x, y, anchor, kind });
}

fn text_kind(text: String, w: Option<f32>, style: TextStyle, lock_width: bool) -> RegionKind {
    let mut k = RegionKind::new_text(text);
    if let RegionKind::Text { width, style: s, lock_width: l, .. } = &mut k {
        if let Some(w) = w {
            *width = w;
        }
        *s = style;
        *l = lock_width;
    }
    k
}

fn note(text: &str, w: Option<f32>) -> RegionKind {
    text_kind(text.to_string(), w, TextStyle::default(), false)
}

/// A data component's output name (from `<outputs>`) and the table values of its OLE payload.
fn component_table(cx: &Cx, body: Node) -> Option<(String, crate::component::Table)> {
    let id = body.attribute("item-idref")?;
    let name = kids(child(body, "outputs")?)
        .into_iter()
        .find(|n| lname(*n) == "id")
        .map(|n| n.text().unwrap_or("").trim().to_string())
        .filter(|n| !n.is_empty())?;
    let table = crate::component::table(&cx.item_bytes(id)?)?;
    Some((name, table))
}

fn component_plot3d(cx: &mut Cx, body: Node, bytes: &[u8], w: Option<f32>, h: Option<f32>) -> Option<RegionKind> {
    let contents = crate::xmcd_3d::read_contents(bytes)?;
    let (kind, view) = crate::xmcd_3d::appearance(&contents)?;
    let nodes = kids(child(body, "inputs")?);
    let root = match nodes.as_slice() { [n] => *n, _ => return None };
    let inner = if lname(root) == "parens" { *kids(root).first()? } else { root };
    let expr = match lname(inner) {
        "placeholder" => String::new(),
        "sequence" if kind == crate::plot3d::Plot3dKind::Scatter => {
            let args = conv_all(cx, &kids(inner)).ok()?;
            if args.len() != 3 { return None }
            format!("({})", args.iter().map(ToString::to_string).collect::<Vec<_>>().join(", "))
        }
        "sequence" => return None,
        _ => conv(cx, inner).ok()?.to_string(),
    };
    // Keep the original object intact if its native editor tree cannot be rewritten.
    let args = crate::xmcd_3d::inputs(kind, &expr, true)?;
    crate::xmcd_plot_write::ComponentInput::new(&args)?;
    Some(RegionKind::Plot3d {
        kind, expr, width: w.unwrap_or(340.0), height: h.unwrap_or(280.0), view, fmt: Default::default(),
        mathcad_format: Some(base64::engine::general_purpose::STANDARD.encode(contents)),
    })
}

fn image_kind(cx: &Cx, reg: Node, raw: (Option<f32>, Option<f32>)) -> Option<RegionKind> {
    let png = cx.picture(reg)?;
    Some(RegionKind::Image { mathcad_3d: None, png_base64: png, width: raw.0.unwrap_or(200.0).max(4.0), height: raw.1.unwrap_or(120.0).max(4.0) })
}

fn convert_region(cx: &mut Cx, reg: Node, body: Node, w: Option<f32>, h: Option<f32>, raw: (Option<f32>, Option<f32>)) -> RegionKind {
    match lname(body) {
        "math" => convert_math(cx, body, w),
        "text" => convert_text(cx, body, w),
        "plot" => {
            let decoded = if body.attribute("item-idref").is_some() { plot_from_binary(cx, body, w, h) } else { convert_plot(cx, body, w, h) };
            match decoded {
                Ok(k) => k,
                Err(e) => match image_kind(cx, reg, raw) {
                    Some(img) => {
                        cx.warn(format!("график ({e}) импортирован как рисунок"));
                        img
                    }
                    None => {
                        cx.warn(format!("график не импортирован ({e})"));
                        note("[График не импортирован]", w)
                    }
                },
            }
        }
        "reference" if reference_href(reg, body).is_some() => RegionKind::Reference { href: reference_href(reg, body).unwrap_or_default() },
        // `<png>`, `<jpeg>`: Mathcad's own picture regions; the image is the region's payload
        name @ ("picture" | "image" | "png" | "jpeg" | "jpg" | "gif" | "bmp" | "ole" | "component" | "reference") => {
            if name == "component" && crate::xmcd_3d::is_plot(body) {
                if let Some(bytes) = body.attribute("item-idref").and_then(|id| cx.item_bytes(id)) {
                    if let Some(plot) = component_plot3d(cx, body, &bytes, w, h) {
                        return plot;
                    }
                    let preview = cx.rendering(reg);
                    let message = if preview.is_some() {
                        "XMath показывает предпросмотр этого 3D-графика."
                    } else {
                        "XMath не может показать этот 3D-график. В листе нет сохранённого предпросмотра."
                    };
                    cx.warn(format!("{message} Исходный компонент сохраняется для редактирования в Mathcad."));
                    return RegionKind::Image {
                        png_base64: preview.unwrap_or_default(),
                        width: raw.0.unwrap_or(340.0), height: raw.1.unwrap_or(280.0),
                        mathcad_3d: Some(crate::xmcd_3d::preserve(body, &bytes)),
                    };
                }
            } else if name == "component" {
                if let Some((output, values)) = component_table(cx, body) {
                    cx.tables.push((output, values));
                }
            }
            match image_kind(cx, reg, raw) {
                Some(img) => {
                    if !matches!(name, "picture" | "image" | "png" | "jpeg" | "jpg" | "gif" | "bmp") {
                        cx.warn(format!("объект <{name}> импортирован как рисунок"));
                    }
                    img
                }
                None if matches!(name, "picture" | "image" | "png" | "jpeg" | "jpg" | "gif" | "bmp") => {
                cx.warn("рисунок не импортирован");
                note("[Рисунок не импортирован]", w)
            }
                None => {
                    cx.warn(format!("область типа <{name}> не поддерживается"));
                    note(&format!("[Область «{name}» не импортирована]"), w)
                }
            }
        }
        other => {
            cx.warn(format!("область типа <{other}> не поддерживается"));
            note(&format!("[Область «{other}» не импортирована]"), w)
        }
    }
}

/// Paper, orientation and margins (points) of `<pageModel>`.
fn read_page_model(ws: &mut Worksheet, pm: Node) {
    let pt_mm = 25.4 / 72.0;
    let paper = match pm.attribute("paper-code").map(str::trim) {
        Some("1") => Some(Paper::Letter),
        Some("5") => Some(Paper::Legal),
        Some("8") => Some(Paper::A3),
        Some("9") => Some(Paper::A4),
        Some("11") => Some(Paper::A5),
        _ => None,
    };
    if let Some(p) = paper {
        ws.page.paper = p;
    }
    ws.page.landscape = pm.attribute("orientation").is_some_and(|o| o.trim().eq_ignore_ascii_case("landscape"));
    if let Some(m) = child(pm, "margins") {
        let get = |n: &str| num_attr(m, n).map(|v| (v * pt_mm).clamp(0.0, 100.0));
        if let (Some(l), Some(r), Some(t), Some(b)) = (get("left"), get("right"), get("top"), get("bottom")) {
            ws.page.margins = [l, t, r, b];
        }
    }
}

/// The path of a referenced worksheet: the relative `<link href>` Mathcad writes next to the
/// reference, otherwise the file name of the original document.
fn reference_href(reg: Node, body: Node) -> Option<String> {
    if let Some(h) = child(reg, "link").and_then(|l| l.attribute("href")).map(str::trim).filter(|h| !h.is_empty()) {
        let h = h.replace('\\', "/");
        return Some(h.strip_prefix("./").unwrap_or(&h).to_string());
    }
    let h = child(body, "originRef").and_then(|o| o.attribute("href")).map(str::trim).filter(|h| !h.is_empty())?;
    h.rsplit(['\\', '/']).next().filter(|n| !n.is_empty()).map(str::to_string)
}

// ---------------------------------------------------------------------- math

fn convert_math(cx: &mut Cx, math: Node, w: Option<f32>) -> RegionKind {
    let Some(top) = kids(math).into_iter().next() else {
        cx.warn("пустая математическая область");
        return note("[Пустая область]", w);
    };
    // a bare comma list (axis labels next to plots, `a, b, c`) is shown as text
    if lname(top) == "sequence" {
        let mut items = Vec::new();
        for k in kids(top) {
            if lname(k) == "placeholder" {
                continue;
            }
            match conv(cx, k) {
                Ok(e) => items.push(e.to_string()),
                Err(e) => cx.warn(format!("элемент списка отброшен ({e})")),
            }
        }
        return note(&items.join(", "), w);
    }
    let has_program = math.descendants().any(|n| n.is_element() && lname(n) == "program");
    let fallback = |cx: &mut Cx, why: String| {
        if has_program {
            cx.warn(format!("программа Mathcad не импортирована ({why}), область преобразована в текст"));
            note(&format!("[Программа Mathcad не поддерживается]\n{}", dump(top)), w)
        } else {
            cx.warn(format!("{why}; область преобразована в текст"));
            note(&dump(top), w)
        }
    };
    match conv_stmt(cx, top) {
        Ok(stmt) => {
            let src = stmt.to_string();
            match parse_statement(&src) {
                Ok(_) => RegionKind::Math { source: src },
                Err(e) => fallback(cx, format!("сгенерированное выражение «{src}» не разбирается: {}", e.msg)),
            }
        }
        Err(e) => fallback(cx, e),
    }
}

fn conv_stmt(cx: &mut Cx, n: Node) -> R<Stmt> {
    let ks = kids(n);
    match lname(n) {
        "define" | "globalDefine" => {
            if ks.len() != 2 {
                return Err("определение должно содержать две части".into());
            }
            let target = conv_target(cx, ks[0])?;
            // `d := expr = unit`: the right side is an `<eval>` holding the expression,
            // the display unit and the cached result
            if lname(ks[1]) == "symEval" {
                // `d := expr →`: the definition shows its symbolic result
                let (expr, ops) = conv_sym(cx, ks[1])?;
                return Ok(Stmt::Symbolic { target: Some((target, lname(n) == "globalDefine")), expr, ops });
            }
            let (expr, show) = if lname(ks[1]) == "eval" {
                let (expr, unit) = conv_eval(cx, ks[1])?;
                (expr, Some(unit))
            } else {
                (conv(cx, ks[1])?, None)
            };
            Ok(Stmt::Define { target, expr, global: lname(n) == "globalDefine", show })
        }
        "eval" => {
            let (expr, unit) = conv_eval(cx, n)?;
            Ok(Stmt::Eval { expr, unit })
        }
        "symEval" => {
            let (expr, ops) = conv_sym(cx, n)?;
            Ok(Stmt::Symbolic { target: None, expr, ops })
        }
        _ => Ok(Stmt::Show(conv(cx, n)?)),
    }
}

/// The content of a `<symEval>`: the expression and its keyword operations (the saved
/// `<symResult>` is recomputed).
fn conv_sym(cx: &mut Cx, n: Node) -> R<(Expr, Vec<SymOp>)> {
    let mut expr = None;
    let mut ops = Vec::new();
    for k in kids(n) {
        let name = lname(k);
        if name == "symResult" || name == "placeholder" {
            continue;
        }
        if name == "command" {
            // Mathcad: <command> <id>kw</id> </command> or <command> <sequence> <id>kw</id> args… </sequence> </command>
            for c in kids(k) {
                let parts = if lname(c) == "sequence" { kids(c) } else { vec![c] };
                let Some((head, rest)) = parts.split_first() else { continue };
                let kw = head.text().map(|t| t.trim().to_string()).unwrap_or_default();
                if kw.is_empty() {
                    continue;
                }
                let mut args = Vec::new();
                for a in rest {
                    match conv(cx, *a) {
                        Ok(e) => args.push(e),
                        Err(e) => cx.warn(format!("аргумент ключевого слова отброшен ({e})")),
                    }
                }
                ops.push(SymOp { name: kw, args });
            }
            continue;
        }
        if name.to_lowercase().contains("keyword") || name == "modifier" {
            // keyword (simplify, solve, ...) with optional arguments
            let kw = k
                .attribute("name")
                .map(|s| s.trim().to_string())
                .or_else(|| k.text().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty());
            let Some(kw) = kw else {
                // a list of keywords: every child element is one
                for kk in kids(k) {
                    let nm = kk.attribute("name").map(str::to_string).or_else(|| kk.text().map(|t| t.trim().to_string())).unwrap_or_default();
                    if !nm.is_empty() {
                        ops.push(SymOp { name: nm, args: Vec::new() });
                    }
                }
                continue;
            };
            let mut args = Vec::new();
            for kk in kids(k) {
                match conv(cx, kk) {
                    Ok(e) => args.push(e),
                    Err(e) => cx.warn(format!("аргумент ключевого слова отброшен ({e})")),
                }
            }
            ops.push(SymOp { name: kw, args });
            continue;
        }
        if expr.is_none() {
            expr = Some(conv(cx, k)?);
        }
    }
    Ok((expr.ok_or("пустое символьное вычисление")?, ops))
}

/// The content of an `<eval>`: the expression and its optional display unit
/// (the cached `<result>` is recomputed).
fn conv_eval(cx: &mut Cx, n: Node) -> R<(Expr, Option<Expr>)> {
    let mut expr = None;
    let mut unit = None;
    for k in kids(n) {
        match lname(k) {
            "result" => {}
            "unitOverride" => {
                if let Some(u) = kids(k).into_iter().next() {
                    if lname(u) != "placeholder" {
                        match conv(cx, u) {
                            Ok(e) => unit = Some(e),
                            Err(e) => cx.warn(format!("единица вывода отброшена ({e})")),
                        }
                    }
                }
            }
            _ if expr.is_none() => expr = Some(conv(cx, k)?),
            _ => {}
        }
    }
    Ok((expr.ok_or("пустое вычисление")?, unit))
}

fn conv_target(cx: &mut Cx, n: Node) -> R<Target> {
    match lname(n) {
        "matrix" => {
            let rows: usize = n.attribute("rows").and_then(|s| s.trim().parse().ok()).unwrap_or(0);
            let cols: usize = n.attribute("cols").and_then(|s| s.trim().parse().ok()).unwrap_or(0);
            if rows != 1 && cols != 1 {
                return Err("недопустимая левая часть определения (матрица имён)".into());
            }
            let mut names = Vec::new();
            for k in kids(n) {
                names.push(id_name(k).map_err(|_| "недопустимая левая часть определения: в векторе должны быть имена".to_string())?);
            }
            if names.is_empty() {
                return Err("пустой вектор имён".into());
            }
            Ok(Target::Vector(names))
        }
        "function" => {
            let ks = kids(n);
            let name = id_name(*ks.first().ok_or("функция без имени")?)?;
            let mut params = Vec::new();
            for bv in ks.iter().filter(|k| lname(**k) == "boundVars") {
                for p in kids(*bv) {
                    params.push(id_name(p)?);
                }
            }
            Ok(Target::Func(name, params))
        }
        _ => match conv(cx, n)? {
            Expr::Var(v) => Ok(Target::Var(v)),
            Expr::Index(base, idx) => match *base {
                Expr::Var(v) => Ok(Target::Indexed(v, idx)),
                _ => Err("недопустимая левая часть определения".into()),
            },
            // `M⟨j⟩ := v`
            Expr::MatCol(base, j) => match *base {
                Expr::Var(v) => Ok(Target::MatCol(v, j)),
                _ => Err("недопустимая левая часть определения".into()),
            },
            Expr::Call(name, args) => {
                let mut ps = Vec::new();
                for a in args {
                    match a {
                        Expr::Var(v) => ps.push(v),
                        Expr::Str(s) if crate::fileio::is_write_name(&name) => ps.push(format!("\"{s}\"")),
                        _ => return Err("параметры функции должны быть именами".into()),
                    }
                }
                Ok(Target::Func(name, ps))
            }
            _ => Err("недопустимая левая часть определения".into()),
        },
    }
}

fn id_name(n: Node) -> R<String> {
    if lname(n) != "id" {
        return Err(format!("ожидался идентификатор, найден <{}>", lname(n)));
    }
    let mut s: String = n.text().unwrap_or("").trim().to_string();
    if s.is_empty() {
        return Err("пустой идентификатор".into());
    }
    if let Some(sub) = n.attribute("subscript").map(str::trim).filter(|x| !x.is_empty()) {
        s.push('.');
        s.push_str(sub.trim_end_matches('.'));
    }
    Ok(s)
}

fn bin(op: BinOp, a: Expr, b: Expr) -> Expr {
    Expr::Binary(op, Box::new(a), Box::new(b))
}

fn need(args: &[Node], n: usize, what: &str) -> R<()> {
    if args.len() == n {
        Ok(())
    } else {
        Err(format!("операция {what} ожидает {n} аргумент(ов), найдено {}", args.len()))
    }
}

fn conv_all(cx: &mut Cx, args: &[Node]) -> R<Vec<Expr>> {
    let mut out = Vec::new();
    for a in args {
        if lname(*a) == "sequence" {
            for k in kids(*a) {
                out.push(conv(cx, k)?);
            }
        } else {
            out.push(conv(cx, *a)?);
        }
    }
    Ok(out)
}

fn fold(op: BinOp, mut v: Vec<Expr>) -> R<Expr> {
    if v.is_empty() {
        return Err("операция без аргументов".into());
    }
    let first = v.remove(0);
    Ok(v.into_iter().fold(first, |acc, e| bin(op, acc, e)))
}

fn conv(cx: &mut Cx, n: Node) -> R<Expr> {
    match lname(n) {
        "id" => Ok(Expr::Var(id_name(n)?)),
        "real" => {
            let t = n.text().unwrap_or("").trim();
            t.parse::<f64>().map(Expr::Num).map_err(|_| format!("некорректное число «{t}»"))
        }
        "imag" => {
            let t = n.text().unwrap_or("").trim();
            let v = if t.is_empty() { 1.0 } else { t.parse::<f64>().map_err(|_| format!("некорректное число «{t}»"))? };
            Ok(Expr::Imag(v))
        }
        "str" => Ok(Expr::Str(n.text().unwrap_or("").to_string())),
        "placeholder" => {
            cx.warn("незаполненный плейсхолдер ■");
            Ok(Expr::Var("■".into()))
        }
        "parens" => {
            let ks = kids(n);
            need(&ks, 1, "parens")?;
            conv(cx, ks[0])
        }
        "apply" => conv_apply(cx, n),
        "program" => conv_program(cx, n),
        // Mathcad's "on error" operator; older spellings are accepted too
        "tryCatch" | "onError" => {
            let ks = kids(n);
            need(&ks, 2, "tryCatch")?;
            Ok(Expr::OnError(Box::new(conv(cx, ks[0])?), Box::new(conv(cx, ks[1])?)))
        }
        "matrix" => conv_matrix(cx, n),
        // a local assignment used as an expression (Mathcad's `X[(k ← 2)] := …`)
        "localDefine" => {
            let ks = kids(n);
            need(&ks, 2, "localDefine")?;
            Ok(Expr::LocalDefine(Box::new(conv_target(cx, ks[0])?), Box::new(conv(cx, ks[1])?)))
        }
        // `return` in the failing branch of `on error`
        "return" => {
            let ks = kids(n);
            need(&ks, 1, "return")?;
            Ok(Expr::Return(Box::new(conv(cx, ks[0])?)))
        }
        "break" => Ok(Expr::Break),
        "continue" => Ok(Expr::Continue),
        // a loop or a branch used where a value is expected: `(for …) == 3`
        "for" | "while" | "ifThen" => Ok(Expr::Program(vec![conv_pstmt(cx, n)?])),
        "range" => range_from(cx, &kids(n)),
        "vectorize" => {
            let ks = kids(n);
            Ok(Expr::Vectorize(Box::new(conv(cx, *ks.first().ok_or("пустой оператор vectorize")?)?)))
        }
        "symEval" => {
            cx.warn("оператор <symEval> отброшен");
            let ks = kids(n);
            conv(cx, *ks.first().ok_or("пустой оператор")?)
        }
        "integral" | "derivative" | "summation" | "product" | "rangeSum" | "rangeProduct" => {
            binding(cx, n, &kids(n))
        }
        other => Err(format!("неподдерживаемый элемент <{other}>")),
    }
}

fn conv_matrix(cx: &mut Cx, n: Node) -> R<Expr> {
    let rows: usize = n.attribute("rows").and_then(|s| s.trim().parse().ok()).ok_or("матрица без rows")?;
    let cols: usize = n.attribute("cols").and_then(|s| s.trim().parse().ok()).ok_or("матрица без cols")?;
    let ks = kids(n);
    if rows == 0 || cols == 0 || rows.checked_mul(cols) != Some(ks.len()) {
        return Err("число элементов матрицы не совпадает с rows*cols".into());
    }
    let mut items = Vec::new();
    for k in ks {
        items.push(conv(cx, k)?);
    }
    // Mathcad stores matrices column-major.
    let grid = (0..rows).map(|r| (0..cols).map(|c| items[c * rows + r].clone()).collect()).collect();
    Ok(Expr::Matrix(grid))
}

fn range_from(cx: &mut Cx, args: &[Node]) -> R<Expr> {
    let (firsts, last): (Vec<Expr>, Expr) = match args.len() {
        2 => {
            let f = if lname(args[0]) == "sequence" { conv_all(cx, &args[..1])? } else { vec![conv(cx, args[0])?] };
            (f, conv(cx, args[1])?)
        }
        3 => (vec![conv(cx, args[0])?, conv(cx, args[1])?], conv(cx, args[2])?),
        _ => return Err("некорректный диапазон".into()),
    };
    let mut it = firsts.into_iter();
    match (it.next(), it.next(), it.next()) {
        (Some(a), None, _) => Ok(Expr::Range(Box::new(a), None, Box::new(last))),
        (Some(a), Some(b), None) => Ok(Expr::Range(Box::new(a), Some(Box::new(b)), Box::new(last))),
        _ => Err("некорректный диапазон".into()),
    }
}

fn conv_apply(cx: &mut Cx, n: Node) -> R<Expr> {
    let ks = kids(n);
    let Some((&head, args)) = ks.split_first() else {
        return Err("пустое применение".into());
    };
    let hn = lname(head);
    let un = |cx: &mut Cx, op: UnOp, what: &str| -> R<Expr> {
        need(args, 1, what)?;
        Ok(Expr::Unary(op, Box::new(conv(cx, args[0])?)))
    };
    let two = |cx: &mut Cx, op: BinOp, what: &str| -> R<Expr> {
        need(args, 2, what)?;
        Ok(bin(op, conv(cx, args[0])?, conv(cx, args[1])?))
    };
    match hn {
        "plus" => {
            let v = conv_all(cx, args)?;
            fold(BinOp::Add, v)
        }
        "minus" => {
            if args.len() == 1 {
                un(cx, UnOp::Neg, "minus")
            } else {
                two(cx, BinOp::Sub, "minus")
            }
        }
        "mult" => {
            let v = conv_all(cx, args)?;
            fold(BinOp::Mul, v)
        }
        "div" => two(cx, BinOp::Div, "div"),
        "pow" => two(cx, BinOp::Pow, "pow"),
        "neg" => un(cx, UnOp::Neg, "neg"),
        "factorial" => un(cx, UnOp::Factorial, "factorial"),
        "not" => un(cx, UnOp::Not, "not"),
        "sqrt" => {
            need(args, 1, "sqrt")?;
            Ok(Expr::Call("sqrt".into(), vec![conv(cx, args[0])?]))
        }
        "nthRoot" => {
            // Mathcad stores (root index, radicand); the built-in takes (radicand, index)
            need(args, 2, "nthRoot")?;
            Ok(Expr::Call("nthroot".into(), vec![conv(cx, args[1])?, conv(cx, args[0])?]))
        }
        "absval" => {
            need(args, 1, "absval")?;
            Ok(Expr::Abs(Box::new(conv(cx, args[0])?)))
        }
        "determinant" => {
            need(args, 1, "determinant")?;
            Ok(Expr::Abs(Box::new(conv(cx, args[0])?)))
        }
        // solve-block closers: `Find(x, y)`, `Minerr(...)`, `Maximize(f, x)`, `Minimize(f, x)`
        "Find" | "Minerr" | "Maximize" | "Minimize" => Ok(Expr::Call(hn.to_string(), conv_all(cx, args)?)),
        "equal" => two(cx, BinOp::Eq, "equal"),
        "notEqual" => two(cx, BinOp::Ne, "notEqual"),
        "lessThan" => two(cx, BinOp::Lt, "lessThan"),
        "greaterThan" => two(cx, BinOp::Gt, "greaterThan"),
        "lessOrEqual" => two(cx, BinOp::Le, "lessOrEqual"),
        "greaterOrEqual" => two(cx, BinOp::Ge, "greaterOrEqual"),
        "and" => {
            let v = conv_all(cx, args)?;
            fold(BinOp::And, v)
        }
        "or" => {
            let v = conv_all(cx, args)?;
            fold(BinOp::Or, v)
        }
        "xor" => {
            let v = conv_all(cx, args)?;
            fold(BinOp::Xor, v)
        }
        "parens" => {
            need(args, 1, "parens")?;
            conv(cx, args[0])
        }
        "indexer" => {
            let (b, idx) = args.split_first().ok_or("индексация без аргументов")?;
            let base = conv(cx, *b)?;
            // a multi-index `M[J, k]` comes as a <sequence> of the indices
            let mut flat: Vec<Node> = Vec::new();
            for a in idx {
                if lname(*a) == "sequence" {
                    flat.extend(kids(*a));
                } else {
                    flat.push(*a);
                }
            }
            let idx = conv_all(cx, &flat)?;
            if idx.is_empty() {
                return Err("индексация без индекса".into());
            }
            Ok(Expr::Index(Box::new(base), idx))
        }
        "vectorize" => {
            need(args, 1, "vectorize")?;
            Ok(Expr::Vectorize(Box::new(conv(cx, args[0])?)))
        }
        "matcol" => {
            need(args, 2, "matcol")?;
            Ok(Expr::MatCol(Box::new(conv(cx, args[0])?), Box::new(conv(cx, args[1])?)))
        }
        "transpose" => {
            need(args, 1, "transpose")?;
            Ok(Expr::Call("transpose".into(), vec![conv(cx, args[0])?]))
        }
        "range" => range_from(cx, args),
        // overbar = complex conjugate; ΣV = sum of all elements; `polyroots` has a `method` attribute
        "conjugate" => {
            need(args, 1, "conjugate")?;
            Ok(Expr::Call("conj".into(), vec![conv(cx, args[0])?]))
        }
        "vectorSum" => {
            need(args, 1, "vectorSum")?;
            Ok(Expr::Call("sum".into(), vec![conv(cx, args[0])?]))
        }
        "crossProduct" => Ok(Expr::Call("cross".into(), conv_all(cx, args)?)),
        "polyroots" => {
            need(args, 1, "polyroots")?;
            Ok(Expr::Call("polyroots".into(), vec![conv(cx, args[0])?]))
        }
        "integral" | "derivative" | "summation" | "product" | "rangeSum" | "rangeProduct" => {
            binding(cx, head, args)
        }
        // the symbolic limit: lim(f, x, a), the engine's own form (see symbolic::calculus)
        // (tryCatch is an element carrying its two branches, handled in conv, not an operator)
        "limit" => {
            need(args, 2, "limit")?;
            let lam = args.iter().find(|a| lname(**a) == "lambda").ok_or("<limit> без lambda")?;
            let lk = kids(*lam);
            let var_node = lk
                .iter()
                .filter(|k| lname(**k) == "boundVars")
                .flat_map(|bv| kids(*bv))
                .next()
                .ok_or("lambda без связанной переменной")?;
            let var = id_name(var_node)?;
            let body_node = lk.iter().rev().find(|k| lname(**k) != "boundVars").ok_or("lambda без тела")?;
            Ok(Expr::Call("lim".into(), vec![conv(cx, *body_node)?, Expr::Var(var), conv(cx, args[1])?]))
        }
        "id" => {
            let name = id_name(head)?;
            Ok(Expr::Call(name, conv_all(cx, args)?))
        }
        // `genfit`, `Odesolve`, ... are written as operation elements, but they are ordinary
        // function calls of Mathcad: any head with the name of a built-in becomes a call.
        other if crate::builtins::NAMES.contains(&other) => Ok(Expr::Call(other.to_string(), conv_all(cx, args)?)),
        other => Err(format!("неподдерживаемая операция <{other}>")),
    }
}

// ------------------------------------------------------------------ programs

fn conv_program(cx: &mut Cx, n: Node) -> R<Expr> {
    let stmts = conv_pstmts(cx, &kids(n))?;
    if stmts.is_empty() {
        return Err("пустая программа".into());
    }
    Ok(Expr::Program(stmts))
}

/// Statements of a program; `otherwise` is attached to the preceding `if`.
fn conv_pstmts(cx: &mut Cx, nodes: &[Node]) -> R<Vec<PStmt>> {
    let mut out: Vec<PStmt> = Vec::new();
    for n in nodes {
        if lname(*n) == "program" {
            out.extend(conv_pstmts(cx, &kids(*n))?);
            continue;
        }
        // `[a⟨0⟩; b⟨0⟩] ← [2; 3]`: a vector of indexed names, one assignment per element
        if lname(*n) == "localDefine" {
            if let Some(stmts) = conv_vector_elements(cx, *n)? {
                out.extend(stmts);
                continue;
            }
        }
        if lname(*n) == "otherwise" {
            let ks = kids(*n);
            need(&ks, 1, "otherwise")?;
            let body = conv_body(cx, ks[0])?;
            match out.last_mut() {
                Some(PStmt::If { else_: e @ None, .. }) => *e = Some(body),
                _ => return Err("otherwise без предшествующего if".into()),
            }
        } else {
            out.push(conv_pstmt(cx, *n)?);
        }
    }
    Ok(out)
}

/// A loop or branch body: a nested program is flattened, a single statement is wrapped.
fn conv_body(cx: &mut Cx, n: Node) -> R<Vec<PStmt>> {
    match lname(n) {
        "program" => conv_pstmts(cx, &kids(n)),
        _ => Ok(vec![conv_pstmt(cx, n)?]),
    }
}

/// `[a⟨0⟩; b⟨0⟩] ← [2; 3]` — a vector target whose elements are not simple names. Returns
/// `None` when the target is an ordinary vector of names (or not a vector at all).
fn conv_vector_elements(cx: &mut Cx, n: Node) -> R<Option<Vec<PStmt>>> {
    let ks = kids(n);
    if ks.len() != 2 || lname(ks[0]) != "matrix" {
        return Ok(None);
    }
    let targets = kids(ks[0]);
    if targets.iter().all(|t| lname(*t) == "id") {
        return Ok(None);
    }
    if lname(ks[1]) != "matrix" {
        return Err("вектор из индексов можно определить только вектором значений".into());
    }
    let values = match conv_matrix(cx, ks[1])? {
        Expr::Matrix(rows) => rows.into_iter().flatten().collect::<Vec<Expr>>(),
        _ => return Err("вектор из индексов можно определить только вектором значений".into()),
    };
    if values.len() != targets.len() {
        return Err("число элементов в векторе не совпадает с числом имён слева".into());
    }
    let mut out = Vec::with_capacity(targets.len());
    for (t, v) in targets.into_iter().zip(values) {
        out.push(PStmt::Assign(conv_target(cx, t)?, v));
    }
    Ok(Some(out))
}

fn conv_pstmt(cx: &mut Cx, n: Node) -> R<PStmt> {
    let ks = kids(n);
    match lname(n) {
        "localDefine" => {
            need(&ks, 2, "localDefine")?;
            Ok(PStmt::Assign(conv_target(cx, ks[0])?, conv(cx, ks[1])?))
        }
        "ifThen" => {
            need(&ks, 2, "ifThen")?;
            Ok(PStmt::If { cond: conv(cx, ks[0])?, then: conv_body(cx, ks[1])?, else_: None })
        }
        "for" => {
            need(&ks, 3, "for")?;
            let var = id_name(ks[0])?;
            let iter = conv(cx, ks[1])?;
            Ok(PStmt::For { var, iter, body: conv_body(cx, ks[2])? })
        }
        "while" => {
            need(&ks, 2, "while")?;
            Ok(PStmt::While { cond: conv(cx, ks[0])?, body: conv_body(cx, ks[1])? })
        }
        "break" => Ok(PStmt::Break),
        "continue" => Ok(PStmt::Continue),
        "return" => {
            need(&ks, 1, "return")?;
            Ok(PStmt::Return(conv(cx, ks[0])?))
        }
        "parens" if ks.len() == 1 && matches!(lname(ks[0]), "break" | "continue" | "return" | "localDefine") => {
            conv_pstmt(cx, ks[0])
        }
        _ => Ok(PStmt::Expr(conv(cx, n)?)),
    }
}

/// Integral, derivative, sums and products: a lambda plus bounds.
fn binding(cx: &mut Cx, op: Node, args: &[Node]) -> R<Expr> {
    let name = lname(op);
    let lam = args.iter().find(|a| lname(**a) == "lambda").ok_or_else(|| format!("<{name}> без lambda"))?;
    let lk = kids(*lam);
    let mut vars = Vec::new();
    for bv in lk.iter().filter(|k| lname(**k) == "boundVars") {
        for p in kids(*bv) {
            vars.push(id_name(p)?);
        }
    }
    let var = vars.into_iter().next().ok_or("lambda без связанной переменной")?;
    let body_node = lk.iter().rev().find(|k| lname(**k) != "boundVars").ok_or("lambda без тела")?;
    let body = conv(cx, *body_node)?;
    let mut rest: Vec<Node> = Vec::new();
    // the order of a derivative is either an attribute or a `<degree>` element
    let mut degree: Option<f64> = None;
    for a in args.iter().filter(|a| lname(**a) != "lambda") {
        match lname(*a) {
            "bounds" => rest.extend(kids(*a)),
            "degree" => {
                degree = kids(*a)
                    .first()
                    .and_then(|n| n.text())
                    .and_then(|t| t.trim().parse::<f64>().ok());
            }
            _ => rest.push(*a),
        }
    }
    let mut bounds = conv_all(cx, &rest)?;
    if bounds.len() == 1 {
        if let Expr::Range(a, None, b) = bounds[0].clone() {
            bounds = vec![*a, *b];
        }
    }
    let v = Expr::Var(var);
    match name {
        "integral" => {
            if bounds.len() != 2 {
                return Err("неопределённые интегралы не поддерживаются".into());
            }
            let mut it = bounds.into_iter();
            let (a, b) = (it.next().unwrap(), it.next().unwrap());
            Ok(Expr::Call("integrate".into(), vec![body, v, a, b]))
        }
        "derivative" => {
            if let Some(p) = bounds.first() {
                if *p != v {
                    cx.warn("значение производной в точке заменено производной по переменной");
                }
            }
            let order = op
                .attribute("order")
                .and_then(|s| s.trim().parse::<f64>().ok())
                .or(degree)
                .unwrap_or(1.0);
            // d^n/dx^n is a nest of first derivatives (the third argument of `diff` is a point)
            let mut e = body;
            for _ in 0..(order.max(1.0) as usize).min(12) {
                e = Expr::Call("diff".into(), vec![e, v.clone()]);
            }
            Ok(e)
        }
        "summation" | "product" if bounds.is_empty() => {
            // `Σ_i f(i)` over a range variable `i`
            let f = if name == "summation" { "sum" } else { "prod" };
            Ok(Expr::Call(f.into(), vec![v, body]))
        }
        "summation" | "product" => {
            if bounds.len() != 2 {
                return Err(format!("<{name}> требует две границы"));
            }
            let f = if name == "summation" { "sum" } else { "prod" };
            let mut it = bounds.into_iter();
            let (a, b) = (it.next().unwrap(), it.next().unwrap());
            Ok(Expr::Call(f.into(), vec![v, a, b, body]))
        }
        _ => {
            let f = if name == "rangeSum" { "sum" } else { "prod" };
            Ok(Expr::Call(f.into(), vec![v, body]))
        }
    }
}

// ---------------------------------------------------------------------- text

#[derive(Default)]
struct Stats {
    /// Non-blank characters.
    total: usize,
    bold: usize,
    italic: usize,
    underline: usize,
    /// Non-blank characters per font size (pt, in tenths) and per typeface class.
    sizes: Vec<(f32, usize)>,
    fonts: [usize; 3],
    /// Size and class of the first run, for an empty region.
    first: Option<(f32, TextFont)>,
}

#[derive(Clone, Copy, Default)]
struct Fmt {
    bold: bool,
    italic: bool,
    underline: bool,
    size: Option<f32>,
    font: Option<TextFont>,
}

fn font_index(f: TextFont) -> usize {
    match f {
        TextFont::Sans => 0,
        TextFont::Serif => 1,
        TextFont::Mono => 2,
    }
}

/// Paragraph styles (`textStyle name=… / inlineAttr`) of the worksheet settings.
fn read_text_styles(cx: &mut Cx, settings: Node) {
    for ts in settings.descendants().filter(|n| n.is_element() && lname(*n) == "textStyle") {
        let Some(name) = ts.attribute("name") else { continue };
        let Some(ia) = child(ts, "inlineAttr") else { continue };
        let st = TextStyle {
            size: num_attr(ia, "font-size").map_or(10.0, |s| s.clamp(4.0, 72.0)),
            bold: ia.attribute("font-weight").map_or(false, |w| w == "bold" || w == "700"),
            italic: ia.attribute("font-style") == Some("italic"),
            underline: is_true(ia.attribute("underline")),
            font: ia.attribute("font-family").map_or(TextFont::Sans, TextFont::from_family),
        };
        cx.styles.insert(name.to_string(), st);
    }
}

fn convert_text(cx: &mut Cx, node: Node, w: Option<f32>) -> RegionKind {
    let mut st = Stats::default();
    let mut paras: Vec<String> = Vec::new();
    let ps: Vec<Node> = kids(node).into_iter().filter(|k| lname(*k) == "p").collect();
    if ps.is_empty() {
        let mut s = String::new();
        inline(cx, node, &mut s, Fmt::default(), &mut st);
        paras.push(s);
    } else {
        for (i, p) in ps.iter().enumerate() {
            let base = p.attribute("style").and_then(|n| cx.styles.get(n)).cloned();
            let mut fmt = Fmt::default();
            if let Some(b) = &base {
                fmt = Fmt { bold: b.bold, italic: b.italic, underline: b.underline, size: Some(b.size), font: Some(b.font) };
                if i == 0 {
                    st.first = Some((b.size, b.font));
                }
            }
            let mut s = String::new();
            inline(cx, *p, &mut s, fmt, &mut st);
            paras.push(s);
        }
    }
    let text = paras.iter().map(|p| tidy(p)).collect::<Vec<_>>().join("\n");
    let all = st.total > 0;
    // a region has one style: take what applies to most of the text
    let major = |n: usize| all && n * 2 > st.total;
    // the size and the typeface of most of the characters
    let size = st
        .sizes
        .iter()
        .max_by_key(|s| s.1)
        .map(|s| s.0)
        .or(st.first.map(|f| f.0))
        .unwrap_or(10.0);
    let font = if st.fonts.iter().sum::<usize>() == 0 {
        st.first.map_or(TextFont::Sans, |f| f.1)
    } else {
        // first maximum wins: Sans, Serif, Mono
        let mut best = 0;
        for k in 1..3 {
            if st.fonts[k] > st.fonts[best] {
                best = k;
            }
        }
        [TextFont::Sans, TextFont::Serif, TextFont::Mono][best]
    };
    let style = TextStyle {
        size: size.clamp(4.0, 72.0),
        bold: major(st.bold),
        italic: major(st.italic),
        underline: major(st.underline),
        font,
    };
    // Mathcad always wraps a text region at its stored width ("lock-width" only stops it from
    // being resized automatically), so the width is authoritative.
    text_kind(text, w, style, true)
}

/// Collapses XML pretty-printing whitespace but keeps explicit line breaks.
fn tidy(s: &str) -> String {
    s.split('\n')
        .map(|l| {
            // spaces from `<sp/>` and `<tab/>` are U+00A0 / U+2003 markers: keep them
            let mut out = String::new();
            let mut pending = false;
            for ch in l.chars() {
                if ch == ' ' || ch == '\t' || ch == '\r' {
                    pending = true;
                } else {
                    if pending && !out.is_empty() {
                        out.push(' ');
                    }
                    pending = false;
                    out.push(if ch == '\u{a0}' { ' ' } else { ch });
                }
            }
            out
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

fn inline(cx: &mut Cx, n: Node, out: &mut String, fmt: Fmt, st: &mut Stats) {
    // `inlineAttr` changes the formatting of everything after it in the paragraph
    let mut fmt = fmt;
    for c in n.children() {
        if c.is_text() {
            let t = c.text().unwrap_or("");
            let chars = t.chars().filter(|c| !c.is_whitespace()).count();
            st.total += chars;
            if fmt.bold {
                st.bold += chars;
            }
            if fmt.italic {
                st.italic += chars;
            }
            if fmt.underline {
                st.underline += chars;
            }
            if chars > 0 {
                let sz = fmt.size.unwrap_or(10.0);
                match st.sizes.iter_mut().find(|e| (e.0 - sz).abs() < 0.05) {
                    Some(e) => e.1 += chars,
                    None => st.sizes.push((sz, chars)),
                }
                st.fonts[font_index(fmt.font.unwrap_or_default())] += chars;
            }
            // Pretty-printing newlines inside a paragraph are not line breaks.
            out.push_str(&t.replace('\n', " "));
            continue;
        }
        if !c.is_element() {
            continue;
        }
        let mut f = fmt;
        let name = lname(c);
        match name {
            "b" => f.bold = true,
            "i" => f.italic = true,
            "u" => f.underline = true,
            _ => {}
        }
        if is_true(c.attribute("bold"))
            || matches!(c.attribute("font-weight").or(c.attribute("weight")), Some("bold") | Some("700"))
        {
            f.bold = true;
        }
        if is_true(c.attribute("italic")) || c.attribute("font-style") == Some("italic") {
            f.italic = true;
        }
        if is_true(c.attribute("underline")) {
            f.underline = true;
        }
        if name == "inlineAttr" {
            // explicit "normal" resets, e.g. `<inlineAttr font-weight="normal">`
            if let Some(w) = c.attribute("font-weight") {
                f.bold = w == "bold" || w == "700";
            }
            if let Some(s) = c.attribute("font-style") {
                f.italic = s == "italic";
            }
            if let Some(u) = c.attribute("underline") {
                f.underline = is_true(Some(u));
            }
        }
        if matches!(name, "f" | "inlineAttr") {
            if let Some(sz) = num_attr(c, "font-size").or_else(|| num_attr(c, "size")) {
                f.size = Some(sz.clamp(4.0, 72.0));
            }
            if let Some(fam) = c.attribute("font-family").or_else(|| c.attribute("family")) {
                f.font = Some(TextFont::from_family(fam));
            }
        }
        match name {
            "br" => out.push('\n'),
            "sp" => {
                let n = c.attribute("count").and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(1).clamp(1, 64);
                out.extend(std::iter::repeat('\u{a0}').take(n));
            }
            "tab" => out.push_str("\u{a0}\u{a0}\u{a0}\u{a0}"),
            "sub" => {
                out.push('_');
                inline(cx, c, out, f, st);
            }
            "sup" => {
                out.push('^');
                inline(cx, c, out, f, st);
            }
            "math" => {
                if let Some(top) = kids(c).into_iter().next() {
                    let s = match conv_stmt(cx, top) {
                        Ok(stmt) => stmt.to_string(),
                        Err(_) => dump(top),
                    };
                    out.push_str(&s);
                }
            }
            "region" => {
                // an embedded region (inline formula): its math, as text
                if let Some(m) = kids(c).into_iter().find(|k| lname(*k) == "math") {
                    if let Some(top) = kids(m).into_iter().next() {
                        let s = match conv_stmt(cx, top) {
                            Ok(stmt) => stmt.to_string(),
                            Err(_) => dump(top),
                        };
                        out.push_str(&s);
                    }
                }
            }
            "rendering" => {}
            "inlineAttr" => {
                // formatting that applies to the rest of the paragraph (and to the content)
                inline(cx, c, out, f, st);
                fmt = f;
            }
            _ => inline(cx, c, out, f, st),
        }
    }
}

// ---------------------------------------------------------- stored results

/// Mathcad's `<result>` of the evaluation in a math region.
fn extract_expected(math: Node) -> Option<Expected> {
    let top = kids(math).into_iter().next()?;
    let eval = match lname(top) {
        "eval" | "symEval" => top,
        "define" | "globalDefine" => kids(top).into_iter().nth(1).filter(|k| matches!(lname(*k), "eval" | "symEval"))?,
        _ => return None,
    };
    if let Some(err) = math.attribute("error") {
        return Some(Expected::Error(err.to_string()));
    }
    let result_name = if lname(eval) == "symEval" { "symResult" } else { "result" };
    let result = eval.children().find(|c| c.is_element() && lname(*c) == result_name)?;
    let body = kids(result).into_iter().next()?;
    let has_override = kids(eval)
        .into_iter()
        .any(|k| lname(k) == "unitOverride" && kids(k).into_iter().next().is_some_and(|u| lname(u) != "placeholder"));
    let mut v = parse_result(body)?;
    // a bare number next to a display unit is that many display units, not that many SI units
    v.display_unit = has_override && lname(body) != "unitedValue" && v.text.is_none();
    Some(Expected::Value(v))
}

fn parse_f(n: Node) -> Option<f64> {
    n.text().and_then(|t| t.trim().parse::<f64>().ok())
}

/// One scalar: `real`, `imag`, `complex(real?, imag?)`, `str`.
fn parse_scalar(n: Node) -> Option<(f64, f64)> {
    match lname(n) {
        "real" => parse_f(n).map(|v| (v, 0.0)),
        "imag" => Some((0.0, parse_f(n).unwrap_or(1.0))),
        "complex" => {
            let mut z = (0.0, 0.0);
            for k in kids(n) {
                match lname(k) {
                    "real" => z.0 = parse_f(k)?,
                    "imag" => z.1 = parse_f(k).unwrap_or(1.0),
                    _ => return None,
                }
            }
            Some(z)
        }
        _ => None,
    }
}

fn parse_result(n: Node) -> Option<ExpectedValue> {
    let mut unit: Option<(f64, f64, Dim, Option<String>)> = None; // (factor, offset, dim, unknown)
    let mut core = n;
    if lname(n) == "unitedValue" {
        let ks = kids(n);
        core = *ks.first()?;
        if let Some(um) = ks.iter().find(|k| lname(**k) == "unitMonomial") {
            unit = Some(unit_of(*um));
        }
    }
    let (factor, offset, dim, unknown) = unit.unwrap_or((1.0, 0.0, Dim::NONE, None));
    let scale = |(re, im): (f64, f64)| ((re + offset) * factor, im * factor);
    let (rows, cols, data, text, texts) = match lname(core) {
        "str" => (1, 1, Vec::new(), Some(core.text().unwrap_or("").to_string()), Vec::new()),
        "matrix" => {
            let rows: usize = core.attribute("rows")?.trim().parse().ok()?;
            let cols: usize = core.attribute("cols")?.trim().parse().ok()?;
            let ks = kids(core);
            if rows * cols != ks.len() || rows == 0 || cols == 0 {
                return None;
            }
            // a table of strings: `PolyLookup(6) = [name; dual; Wythoff]`
            if ks.iter().all(|k| lname(*k) == "str") {
                let cells: Vec<String> = ks.iter().map(|k| k.text().unwrap_or("").to_string()).collect();
                // column-major in the file
                let texts = (0..rows)
                    .flat_map(|r| (0..cols).map(move |c| (r, c)))
                    .map(|(r, c)| cells[c * rows + r].clone())
                    .collect();
                return Some(ExpectedValue {
                    rows,
                    cols,
                    data: Vec::new(),
                    dim,
                    text: None,
                    texts,
                    display_unit: false,
                    unknown_unit: unknown,
                });
            }
            let mut items = Vec::with_capacity(ks.len());
            for k in ks {
                items.push(scale(parse_scalar(k)?));
            }
            // column-major in the file
            let data = (0..rows).flat_map(|r| (0..cols).map(move |c| (r, c))).map(|(r, c)| items[c * rows + r]).collect();
            (rows, cols, data, None, Vec::new())
        }
        _ => (1, 1, vec![scale(parse_scalar(core)?)], None, Vec::new()),
    };
    Some(ExpectedValue { rows, cols, data, dim, text, texts, display_unit: false, unknown_unit: unknown })
}

/// SI factor, zero-point offset and dimension of a `unitMonomial`.
fn unit_of(um: Node) -> (f64, f64, Dim, Option<String>) {
    let refs: Vec<Node> = kids(um).into_iter().filter(|k| lname(*k) == "unitReference").collect();
    let mut factor = 1.0;
    let mut offset = 0.0;
    let mut dim = Dim::NONE;
    let mut unknown = None;
    // a monomial whose references all have power 0 says nothing about the unit: Mathcad writes
    // that for `1/s` results of the Timefreq sheet, while its own display shows `1/s`
    let degenerate = !refs.is_empty()
        && refs.iter().all(|r| {
            r.attribute("power-numerator").map(str::trim) == Some("0")
        });
    if degenerate {
        return (1.0, 0.0, Dim::NONE, Some("единица со степенью 0".into()));
    }
    for r in &refs {
        let name = r.attribute("unit").unwrap_or("");
        let num: i32 = r.attribute("power-numerator").and_then(|s| s.trim().parse().ok()).unwrap_or(1);
        let den: i32 = r.attribute("power-denominator").and_then(|s| s.trim().parse().ok()).unwrap_or(1);
        let power = num as f64 / den.max(1) as f64;
        match mathcad_unit(name) {
            Some(u) => {
                factor *= u.factor.powf(power);
                match u.dim.powf(power) {
                    Some(d) => dim = dim.mul(d),
                    None => unknown = Some(name.to_string()),
                }
                if u.offset != 0.0 && refs.len() == 1 && num == 1 && den == 1 {
                    offset = u.offset;
                }
            }
            None => unknown = Some(name.to_string()),
        }
    }
    (factor, offset, dim, unknown)
}

/// Mathcad's internal unit names (as in `unitReference unit="…"`) to xmath units.
fn mathcad_unit(name: &str) -> Option<&'static units::UnitDef> {
    let direct = |n: &str| units::lookup(n);
    let base: &[(&str, &str)] = &[
        ("meter", "m"),
        ("gram", "gm"),
        ("second", "s"),
        ("ampere", "A"),
        ("kelvin", "K"),
        ("mole", "mol"),
        ("candela", "cd"),
        ("base_currency", "¤"),
        ("liter", "L"),
        ("hertz", "Hz"),
        ("newton", "N"),
        ("pascal", "Pa"),
        ("joule", "J"),
        ("watt", "W"),
        ("coulomb", "C"),
        ("volt", "V"),
        ("ohm", "Ω"),
        ("siemens", "S"),
        ("farad", "F"),
        ("henry", "H"),
        ("weber", "Wb"),
        ("tesla", "T"),
        ("bar", "bar"),
        ("gauss", "gauss"),
        ("becquerel", "Bq"),
        ("gray", "Gy"),
        ("sievert", "Sv"),
        ("calorie", "cal"),
        ("electronvolt", "eV"),
        ("poise", "P"),
        ("stokes", "St"),
        ("radian", "rad"),
        ("degree", "deg"),
    ];
    let fixed: &[(&str, &str)] = &[
        ("micron", "μm"),
        ("angstrom", "Å"),
        ("inch", "in"),
        ("foot", "ft"),
        ("yard", "yd"),
        ("mile", "mi"),
        ("nautical_mile", "nmi"),
        ("mil", "mil"),
        ("kilogram", "kg"),
        ("pound", "lb"),
        ("pound_mass", "lb"),
        ("ounce", "oz"),
        ("ton", "ton"),
        ("tonne", "tonne"),
        ("metric_ton", "tonne"),
        ("slug", "slug"),
        ("minute", "min"),
        ("hour", "hr"),
        ("day", "day"),
        ("week", "wk"),
        ("year", "yr"),
        ("gallon", "gal"),
        ("quart", "qt"),
        ("pint", "pt"),
        ("atmosphere", "atm"),
        ("pounds_per_sq_inch", "psi"),
        ("psi", "psi"),
        ("torr", "torr"),
        ("International_BTU", "BTU"),
        ("BTU", "BTU"),
        ("horsepower", "hp"),
        ("pound_force", "lbf"),
        ("dyne", "dyne"),
        ("erg", "erg"),
        ("degC", "°C"),
        ("degF", "°F"),
        ("degR", "R"),
        ("rankine", "R"),
        ("revolution", "rev"),
        ("acre", "acre"),
        ("hectare", "ha"),
        ("knot", "knot"),
        ("rpm", "rpm"),
        ("percent", "%"),
    ];
    if let Some((_, x)) = fixed.iter().find(|(m, _)| *m == name) {
        return direct(x);
    }
    if let Some((_, x)) = base.iter().find(|(m, _)| *m == name) {
        return direct(x);
    }
    // SI prefixes: kilometer, milligram, microsecond, megapascal, …
    const PREFIXES: &[(&str, &str)] = &[
        ("pico", "p"),
        ("nano", "n"),
        ("micro", "μ"),
        ("milli", "m"),
        ("centi", "c"),
        ("deci", "d"),
        ("hecto", "h"),
        ("kilo", "k"),
        ("mega", "M"),
        ("giga", "G"),
        ("tera", "T"),
    ];
    for (long, short) in PREFIXES {
        if let Some(rest) = name.strip_prefix(long) {
            if let Some((_, b)) = base.iter().find(|(m, _)| *m == rest) {
                if let Some(u) = direct(&format!("{short}{b}")) {
                    return Some(u);
                }
            }
        }
    }
    direct(name)
}

// ---------------------------------------------------------------------- plot

/// A plot stored in Mathcad's binary format (`<plot item-idref="…"/>`).
fn plot_from_binary(cx: &mut Cx, plot: Node, w: Option<f32>, h: Option<f32>) -> R<RegionKind> {
    let id = plot.attribute("item-idref").ok_or("нет item-idref")?;
    let bytes = cx.item_bytes(id).ok_or("не удалось прочитать данные графика")?;
    let info = crate::xmcd_plot::decode_plot(&bytes)?;
    let to_src = |e: &Expr| -> R<String> {
        let s = e.to_string();
        parse_expr(&s).map_err(|er| format!("«{s}»: {}", er.msg))?;
        Ok(s)
    };
    let ys = info.y.iter().map(&to_src).collect::<R<Vec<_>>>()?;
    let mut xs = info.x.iter().map(&to_src).collect::<R<Vec<_>>>()?;
    // one abscissa per trace (the last one repeats), or a single common one
    let per_trace = if xs.len() > 1 && xs.iter().any(|v| v != &xs[0]) {
        while xs.len() < ys.len() {
            xs.push(xs.last().cloned().unwrap_or_default());
        }
        xs.truncate(ys.len());
        Some(xs.clone())
    } else {
        None
    };
    let x = xs.first().cloned().unwrap_or_default();
    let mut k = RegionKind::new_plot();
    if let RegionKind::Plot { x: kx, y: ky, width, height, x_min, x_max, y_min, y_max, xs: kxs, .. } = &mut k {
        *kx = x;
        *ky = ys;
        *kxs = per_trace.unwrap_or_default();
        (*x_min, *x_max, *y_min, *y_max) = (info.x_min, info.x_max, info.y_min, info.y_max);
        if let Some(w) = w {
            *width = w;
        }
        if let Some(h) = h {
            *height = h;
        }
    }
    Ok(k)
}


fn plot_roots<'a, 'i>(n: Node<'a, 'i>) -> Vec<Node<'a, 'i>> {
    n.descendants()
        .filter(|d| d.is_element() && is_math_ns(*d) && d.parent().map_or(true, |p| !is_math_ns(p)))
        .collect()
}

fn plot_expand<'a, 'i>(rs: &[Node<'a, 'i>]) -> Vec<Node<'a, 'i>> {
    let mut out = Vec::new();
    for r in rs {
        if lname(*r) == "sequence" {
            out.extend(kids(*r));
        } else {
            out.push(*r);
        }
    }
    out.into_iter().filter(|n| lname(*n) != "placeholder").collect()
}

fn convert_plot(cx: &mut Cx, plot: Node, w: Option<f32>, h: Option<f32>) -> R<RegionKind> {
    let axis = |names: &[&str]| {
        plot.descendants().find(|d| d.is_element() && names.contains(&norm(lname(*d)).as_str()))
    };
    let (xs, ys) = match (axis(&["xaxis", "xaxes"]), axis(&["yaxis", "yaxes"])) {
        (Some(xa), Some(ya)) => (plot_expand(&plot_roots(xa)), plot_expand(&plot_roots(ya))),
        _ => {
            let rs = plot_roots(plot);
            match rs.len() {
                0 => return Err("не найдены выражения трасс".into()),
                1 => (Vec::new(), plot_expand(&rs)),
                _ => (plot_expand(&rs[..1]), plot_expand(&rs[1..2])),
            }
        }
    };
    if ys.is_empty() {
        return Err("не найдены выражения по оси Y".into());
    }
    let to_src = |cx: &mut Cx, n: Node| -> R<String> {
        let s = conv(cx, n)?.to_string();
        parse_expr(&s).map_err(|e| format!("«{s}»: {}", e.msg))?;
        Ok(s)
    };
    if xs.len() > 1 {
        cx.warn("несколько выражений по оси X, используется первое");
    }
    let x = match xs.first() {
        Some(n) => to_src(cx, *n)?,
        None => String::new(),
    };
    let mut y = Vec::new();
    for n in ys {
        y.push(to_src(cx, n)?);
    }
    let mut k = RegionKind::new_plot();
    if let RegionKind::Plot { x: kx, y: ky, width, height, .. } = &mut k {
        *kx = x;
        *ky = y;
        if let Some(w) = w {
            *width = w;
        }
        if let Some(h) = h {
            *height = h;
        }
    }
    Ok(k)
}

// ---------------------------------------------------------------------- dump

/// Best-effort textual rendering of an arbitrary math node.
fn dump(n: Node) -> String {
    let ks = kids(n);
    match lname(n) {
        "id" => id_name(n).unwrap_or_default(),
        "str" => format!("\"{}\"", n.text().unwrap_or("")),
        "placeholder" => "■".into(),
        "apply" if !ks.is_empty() => {
            let args: Vec<String> = ks[1..].iter().map(|k| dump(*k)).collect();
            let op = match lname(ks[0]) {
                "plus" => Some("+"),
                "minus" => Some("-"),
                "mult" => Some("*"),
                "div" => Some("/"),
                "pow" => Some("^"),
                "equal" => Some("="),
                "notEqual" => Some("≠"),
                "lessThan" => Some("<"),
                "greaterThan" => Some(">"),
                "lessOrEqual" => Some("≤"),
                "greaterOrEqual" => Some("≥"),
                "and" => Some("and"),
                "or" => Some("or"),
                _ => None,
            };
            match op {
                Some("-") if args.len() == 1 => format!("-{}", args[0]),
                Some(op) => format!("({})", args.join(&format!(" {op} "))),
                None => format!("{}({})", dump(ks[0]), args.join(", ")),
            }
        }
        name => {
            if ks.is_empty() {
                let t = n.text().unwrap_or("").trim();
                if t.is_empty() {
                    name.to_string()
                } else {
                    t.to_string()
                }
            } else {
                let inner: Vec<String> = ks.iter().map(|k| dump(*k)).collect();
                match name {
                    "define" if inner.len() == 2 => format!("{} := {}", inner[0], inner[1]),
                    "globalDefine" if inner.len() == 2 => format!("{} ≡ {}", inner[0], inner[1]),
                    "sequence" | "boundVars" => inner.join(", "),
                    _ => format!("{name}({})", inner.join(", ")),
                }
            }
        }
    }
}
