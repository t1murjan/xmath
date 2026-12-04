use base64::{engine::general_purpose::STANDARD, Engine};
use std::io::Read;
use xmath_core::xmcd::import_xmcd;
use xmath_core::xmcd_export::export_xmcd;
use xmath_core::{Output, Plot3dKind, Region, RegionKind, View3d, Worksheet};

const SAMPLE: &str = include_str!("data/components_3d.xmcd");

fn payload(xml: &str, region: &str) -> Vec<u8> {
    let doc = roxmltree::Document::parse(xml).unwrap();
    let reg = doc
        .descendants()
        .find(|n| n.attribute("region-id") == Some(region))
        .unwrap();
    let body = reg
        .children()
        .find(|n| n.has_tag_name("component"))
        .unwrap();
    let item = doc
        .descendants()
        .find(|n| n.attribute("item-id") == body.attribute("item-idref"))
        .unwrap();
    let raw = STANDARD
        .decode(item.text().unwrap().split_whitespace().collect::<String>())
        .unwrap();
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(&raw[..])
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

fn without_comments(mut xml: String) -> String {
    while let Some(start) = xml.find("<!--") {
        let end = start + xml[start..].find("-->").unwrap() + 3;
        xml.replace_range(start..end, "");
    }
    xml
}

#[test]
fn reads_a_mathcad_surface_and_preserves_unsupported_traces() {
    let imported = import_xmcd(SAMPLE).unwrap();
    assert!(matches!(&imported.worksheet.regions[0].kind,
        RegionKind::Plot3d { kind: Plot3dKind::Surface, expr, .. } if expr == "M"));
    assert!(matches!(
        &imported.worksheet.regions[1].kind,
        RegionKind::Image {
            mathcad_3d: Some(_),
            ..
        }
    ));
    // Include an intermediate save in XMath's JSON format and a change of item ids.
    let json = serde_json::to_string(&imported.worksheet).unwrap();
    let saved = export_xmcd(&serde_json::from_str(&json).unwrap());
    assert!(saved.warnings.is_empty());
    assert_eq!(payload(SAMPLE, "526"), payload(&saved.xml, "526"));
    assert!(!saved.xml.contains("<picture>"));
    let back = import_xmcd(&without_comments(saved.xml.clone())).unwrap();
    let original = &imported.worksheet.regions[1].kind;
    assert!(
        matches!((&back.worksheet.regions.iter().find(|r| r.id == 526).unwrap().kind, original),
        (RegionKind::Image { mathcad_3d: Some(a), .. }, RegionKind::Image { mathcad_3d: Some(b), .. })
            if a.payload == b.payload && a.xml.contains("sequence"))
    );
    // Compare the editable expression tree to the original independent writer.
    let original = payload(SAMPLE, "662");
    let written = payload(&saved.xml, "662");
    let editor = |b: &[u8]| {
        let at = b.windows(12).position(|w| w == b"CVSComboItem").unwrap();
        b[286..at].to_vec()
    };
    assert_eq!(editor(&written), editor(&original));
    let remaining_copies = |b: &[u8]| {
        let start = b
            .windows(8)
            .position(|w| w == b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1")
            .unwrap();
        let length = u32::from_le_bytes(b[start - 4..start].try_into().unwrap()) as usize;
        b[start + length..].to_vec()
    };
    assert_eq!(remaining_copies(&written), remaining_copies(&original));
}

#[test]
fn native_plots_recalculate_after_comment_removal_and_edits() {
    let ws =
        serde_json::from_str::<Worksheet>(include_str!("../../../examples/plots.xmath")).unwrap();
    let xml = export_xmcd(&ws).xml;
    assert_eq!(xml.matches("<component ").count(), 4);
    let back = import_xmcd(&without_comments(xml)).unwrap().worksheet;
    let a = ws.evaluate();
    let b = back.evaluate();
    for r in &ws.regions {
        if let RegionKind::Plot3d { kind, .. } = &r.kind {
            let id = &r.id;
            let (Output::Plot3d(before), Output::Plot3d(after)) = (&a[id].output, &b[id].output)
            else {
                panic!("lost plot {id}")
            };
            assert_eq!(&after.kind, kind);
            assert!(
                after.error.is_none() && !after.is_empty(),
                "{id}: {:?}",
                after.error
            );
            assert_eq!((&after.pts, &after.z), (&before.pts, &before.z));
        }
    }

    let mut ws = Worksheet::from_lines("M := [1, 2; 3, 4]\nN := [5, 6; 7, 8]");
    let mut k = RegionKind::new_plot3d(Plot3dKind::Surface);
    let camera = View3d {
        azimuth: 73.0,
        elevation: -22.0,
        zoom: 1.7,
    };
    if let RegionKind::Plot3d { expr, view, .. } = &mut k {
        *expr = "M".into();
        *view = camera;
    }
    ws.regions.push(Region::new(99, 0.0, 300.0, k));
    let exported = export_xmcd(&ws).xml;
    let start = exported.find("<inputs>").unwrap();
    let updated = format!(
        "{}{}",
        &exported[..start],
        exported[start..].replacen(">M</ml:id>", ">N</ml:id>", 1)
    );
    let edited = import_xmcd(&updated).unwrap().worksheet;
    let RegionKind::Plot3d { expr, view, .. } = &edited.regions.last().unwrap().kind else {
        panic!("lost plot")
    };
    assert_eq!(expr, "N");
    assert!(
        (view.azimuth - camera.azimuth).abs() < 1e-4
            && (view.elevation - camera.elevation).abs() < 1e-4
    );
    assert_eq!(view.zoom, camera.zoom);
    let Output::Plot3d(data) = &edited.evaluate()[&99].output else {
        panic!("lost plot")
    };
    assert_eq!(data.z, [5.0, 6.0, 7.0, 8.0]);
}

#[test]
fn inline_matrix_and_unfinished_input_keep_their_plot_regions() {
    let mut ws = Worksheet::default();
    for (id, kind, source) in [
        (1, Plot3dKind::Surface, "[1, 2; 3, 4]"),
        (2, Plot3dKind::Scatter, "[1, 2, 3; 4, 5, 6]"),
        (3, Plot3dKind::Surface, "sin("),
    ] {
        let mut plot = RegionKind::new_plot3d(kind);
        if let RegionKind::Plot3d { expr, .. } = &mut plot {
            *expr = source.into();
        }
        ws.regions
            .push(Region::new(id, 0.0, 300.0 * id as f32, plot));
    }

    let saved = export_xmcd(&ws);
    assert_eq!(saved.warnings.len(), 1);
    assert_eq!(saved.xml.matches("<component ").count(), 3);
    assert!(!saved.xml.contains("<picture>"));
    let back = import_xmcd(&saved.xml).unwrap().worksheet;
    for (orig, imported) in ws.regions.iter().zip(&back.regions) {
        assert_eq!(orig.kind, imported.kind);
    }

    let as_mathcad = import_xmcd(&without_comments(saved.xml)).unwrap().worksheet;
    assert!(
        matches!(&as_mathcad.regions[2].kind, RegionKind::Plot3d { expr, .. } if expr.is_empty())
    );
    let outputs = as_mathcad.evaluate();
    assert!(matches!(&outputs[&1].output, Output::Plot3d(d) if d.z == [1., 2., 3., 4.]));
    assert!(
        matches!(&outputs[&2].output, Output::Plot3d(d) if d.pts == [[1., 2., 3.], [4., 5., 6.]])
    );
}
