//! Classic Mathcad 3D graphs are OLE components. The XML inputs and the four
//! copies of the input in the component's equation editor must agree.
use crate::ast::{BinOp, Expr};
use crate::plot3d::{Plot3dKind, View3d};
use crate::worksheet::{split_top_commas, Region};
use crate::xmcd_plot::write_num;
use crate::xmcd_plot_write::ComponentInput;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::io::{Cursor, Read, Write};

pub(super) const CLSID: &str = "013500E0-1122-11DB-9380-000D56C6051A";
const VERSION: &[u8] = &[1, 0, 9, 0];
const CFB: &[u8] = &[0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1];
const MAX_FORMAT: usize = 256 * 1024;

pub(super) fn read_contents(payload: &[u8]) -> Option<Vec<u8>> {
    let start = payload.windows(CFB.len()).position(|w| w == CFB)?;
    let size =
        u32::from_le_bytes(payload.get(start.checked_sub(4)?..start)?.try_into().ok()?) as usize;
    let mut ole =
        cfb::CompoundFile::open(Cursor::new(payload.get(start..start.checked_add(size)?)?)).ok()?;
    if ole.root_entry().clsid().to_string() != CLSID.to_ascii_lowercase() {
        return None;
    }
    let mut stream = ole.open_stream("Contents").ok()?;
    if stream.len() > MAX_FORMAT as u64 {
        return None;
    }
    let mut contents = Vec::new();
    stream.read_to_end(&mut contents).ok()?;
    Some(contents)
}

/// The final light record ends in 0x4002, followed by its flags, the trace
/// count, and a versioned trace record. Titles before this point vary in length.
fn trace_start(contents: &[u8]) -> Option<usize> {
    if !contents.starts_with(VERSION) {
        return None;
    }
    let marker = [2, 0x40, 1, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 9, 0];
    contents
        .windows(marker.len())
        .position(|w| w == marker)
        .map(|i| i + 12)
}

pub(super) fn appearance(contents: &[u8]) -> Option<(Plot3dKind, View3d)> {
    let trace = trace_start(contents)?;
    let kind = match contents.get(trace + 34..trace + 36)? {
        [0, 0] => Plot3dKind::Surface,
        [1, 0] => Plot3dKind::Contour,
        [2, 0] => Plot3dKind::Scatter,
        [4, 0] => Plot3dKind::Bar,
        _ => return None,
    };
    let number = |at| {
        let n = f64::from_le_bytes(contents.get(at..at + 8)?.try_into().ok()?);
        n.is_finite().then_some(n as f32)
    };
    let view = View3d {
        elevation: number(38)?.to_degrees(),
        azimuth: number(54)?.to_degrees(),
        zoom: number(70)?,
    };
    Some((kind, view.clamped()))
}

pub(super) fn inputs(kind: Plot3dKind, src: &str, imported_grid: bool) -> Option<Vec<Expr>> {
    if src.trim().is_empty() {
        return Some(Vec::new());
    }
    let parts = split_top_commas(src);
    let mut args: Vec<Expr> = parts
        .iter()
        .map(|s| crate::parser::parse_expr(s).ok())
        .collect::<Option<_>>()?;
    // An inline array can be expressed in the editable tree using the same
    // row and column concatenation functions that classic Mathcad evaluates.
    for arg in &mut args {
        if let Expr::Matrix(rows) = arg {
            let cols = rows.first()?.len();
            if cols == 0 || rows.iter().any(|r| r.len() != cols) {
                return None;
            }
            let mut vectors: Vec<Expr> = std::mem::take(rows)
                .into_iter()
                .map(|mut row| {
                    if cols == 1 {
                        row.remove(0)
                    } else {
                        Expr::Call("augment".into(), row)
                    }
                })
                .collect();
            *arg = if vectors.len() > 1 {
                Expr::Call("stack".into(), vectors)
            } else if cols > 1 {
                vectors.remove(0)
            } else {
                Expr::Binary(
                    BinOp::Mul,
                    Box::new(Expr::Call("identity".into(), vec![Expr::Num(1.0)])),
                    Box::new(vectors.remove(0)),
                )
            };
        }
    }
    match args.len() {
        1 if kind == Plot3dKind::Scatter && !imported_grid => {
            // XMath's n × 3 point cloud; Mathcad takes three coordinate vectors.
            let m = args.pop()?;
            let origin = Expr::Var("ORIGIN".into());
            Some(
                (0..3)
                    .map(|i| {
                        let col = if i == 0 {
                            origin.clone()
                        } else {
                            Expr::Binary(
                                BinOp::Add,
                                Box::new(origin.clone()),
                                Box::new(Expr::Num(i as f64)),
                            )
                        };
                        Expr::MatCol(Box::new(m.clone()), Box::new(col))
                    })
                    .collect(),
            )
        }
        1 => Some(args),
        3 if kind == Plot3dKind::Scatter => Some(args),
        _ => None,
    }
}

fn stored_format(s: &str) -> Option<Vec<u8>> {
    if s.len() > MAX_FORMAT.div_ceil(3) * 4 {
        return None;
    }
    STANDARD.decode(s).ok()
}

pub(super) fn format(
    kind: Plot3dKind,
    view: View3d,
    width: f32,
    height: f32,
    saved: Option<&str>,
) -> Vec<u8> {
    let template: &[u8] = match kind {
        Plot3dKind::Surface => include_bytes!("xmcd_3d/surface.bin"),
        Plot3dKind::Contour => include_bytes!("xmcd_3d/contour.bin"),
        Plot3dKind::Scatter => include_bytes!("xmcd_3d/scatter.bin"),
        Plot3dKind::Bar => include_bytes!("xmcd_3d/bar.bin"),
    };
    let previous = saved
        .and_then(stored_format)
        .filter(|c| appearance(c).is_some_and(|(k, _)| k == kind));
    let original_view = previous.as_deref().and_then(appearance).map(|(_, v)| v);
    let mut bytes = previous.unwrap_or_else(|| template.to_vec());
    let view = view.clamped();
    // Component extents use HIMETRIC (0.01 mm). Preserve the title, axis and
    // lighting records and the original native camera precision on a round trip.
    for (offset, pixels) in [(4, width - 2.0), (8, height - 32.0)] {
        bytes[offset..offset + 4]
            .copy_from_slice(&((pixels.max(1.0) * 2540.0 / 96.0).round() as i32).to_le_bytes());
    }
    if original_view != Some(view) {
        for (offset, value) in [
            (38, (view.elevation as f64).to_radians()),
            (54, (view.azimuth as f64).to_radians()),
            (70, view.zoom as f64),
        ] {
            bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes[46..54].copy_from_slice(&0f64.to_le_bytes()); // XMath's camera has no roll
    }
    bytes
}

fn node(class: u16, side: u8, parent: u32, next: &mut u32, out: &mut Vec<u8>) -> u32 {
    let id = *next;
    *next += 1;
    write_num(id, out);
    out.push(0x32);
    out.extend(class.to_be_bytes());
    out.extend([0, 0, side]);
    write_num(parent, out);
    id
}

fn emit_control(parent: u32, next: &mut u32, out: &mut Vec<u8>) {
    node(0x3c01, 0x40, parent, next, out);
    out.extend([0, 0, 10, 0]);
}

/// Serialize an eqRegion, its embedded OLE object and the editor references
/// following it. Node numbers are shared across the entire archive.
pub(super) fn encode(
    region: &Region,
    width: f32,
    height: f32,
    input: &ComponentInput,
    contents: &[u8],
) -> Option<Vec<u8>> {
    let mut ole =
        cfb::CompoundFile::create_with_version(cfb::Version::V3, Cursor::new(Vec::new())).ok()?;
    ole.set_storage_clsid("/", CLSID.parse().ok()?).ok()?;
    ole.create_stream("Contents")
        .ok()?
        .write_all(contents)
        .ok()?;
    ole.flush().ok()?;
    let storage = ole.into_inner().into_inner();

    let mut out = include_bytes!("xmcd_3d/header.bin").to_vec();
    let (x, y) = (region.x.round() as i32, region.y.round() as i32);
    let (w, h) = (
        width.round().max(3.0) as i32,
        height.round().max(33.0) as i32,
    );
    let rect = [
        x,
        y,
        x.saturating_add(w),
        y.saturating_add(h),
        x.saturating_add(w / 2),
        y,
        0,
        region.id as i32,
        0x111,
    ];
    for (dst, value) in out[250..286].chunks_exact_mut(4).zip(rect) {
        dst.copy_from_slice(&value.to_le_bytes());
    }
    let mut next = 19;
    input.write(17, &mut next, &mut out);
    out.extend([0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]);
    write_num(next, &mut out);
    next += 1;
    out.extend(b"\0\x02\0\0\0\x0cCVSComboItem\0\0\0\0\0\0\x10\0\0\0\x07CVSItem\0\0\0\0\0\0\x0f\0\0\0\x3c\x0c\0\0");
    for value in [x.saturating_add(2), y.saturating_add(1), w - 2, h - 32] {
        out.extend(value.to_le_bytes());
    }
    out.extend(b"\xff\xff\0\0\x10\0CVSOleClientItem\0\x01\0\0");
    out.extend((region.id as u32).to_le_bytes());
    out.extend([1, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
    out.extend((storage.len() as u32).to_le_bytes());
    out.extend(storage);
    out.extend([0; 5]);
    input.write(8, &mut next, &mut out);
    out.extend([0, 0, 2, 0]);
    node(0x000f, 0x40, 6, &mut next, &mut out);
    out.extend([0; 3]);
    let pair = node(0x9fc1, 0x80, 6, &mut next, &mut out);
    emit_control(pair, &mut next, &mut out);
    input.write(pair, &mut next, &mut out);
    out.extend([0, 0, 2]);
    emit_control(pair, &mut next, &mut out);
    input.write(pair, &mut next, &mut out);
    out.extend([0, 0, 0, 10, 0]);
    Some(out)
}

pub(super) fn is_plot(node: roxmltree::Node) -> bool {
    node.has_tag_name("component")
        && node
            .attribute("clsid-buddy")
            .is_some_and(|id| id.trim_matches(['{', '}']).eq_ignore_ascii_case(CLSID))
}

/// Carry unsupported multi-trace plots through .xmath and .xmcd. Retain the
/// inherited XML namespaces so arbitrary Mathcad prefixes remain meaningful.
pub(super) fn preserve(n: roxmltree::Node, bytes: &[u8]) -> crate::worksheet::Stored3dComponent {
    use std::fmt::Write as _;
    let source = n.document().input_text();
    let qname = source[n.range()][1..]
        .split([' ', '\t', '\r', '\n', '/', '>'])
        .next()
        .unwrap_or("component");
    let mut xml = format!("<{qname}");
    for ns in n.namespaces() {
        xml.push_str(" xmlns");
        if let Some(name) = ns.name() {
            xml.push(':');
            xml.push_str(name);
        }
        let _ = write!(xml, "=\"{}\"", crate::xmcd_export::esc(ns.uri()));
    }
    for attr in n.attributes() {
        xml.push(' ');
        xml.push_str(&source[attr.range()]);
    }
    xml.push('>');
    for child in n.children() {
        xml.push_str(&source[child.range()]);
    }
    let _ = write!(xml, "</{qname}>");
    crate::worksheet::Stored3dComponent {
        xml,
        payload: STANDARD.encode(bytes),
    }
}

pub(super) fn restore(
    saved: &crate::worksheet::Stored3dComponent,
    item: usize,
) -> Option<(String, Vec<u8>)> {
    let doc = roxmltree::Document::parse(&saved.xml).ok()?;
    let n = doc.root_element();
    if !is_plot(n) {
        return None;
    }
    let attr = n.attribute_node("item-idref")?.range_value();
    let mut xml = saved.xml[n.range()].to_string();
    xml.replace_range(
        attr.start - n.range().start..attr.end - n.range().start,
        &item.to_string(),
    );
    Some((xml, STANDARD.decode(&saved.payload).ok()?))
}
