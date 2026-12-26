//! Stencil document adapters for the shared format registry.

use stencilcraft_doc::{Document, OperationKind};

use crate::{ImportError, bad};

/// Shared capability records used by file dialogs and callers querying format support.
pub use craft_file_import::{
    CAPABILITIES as FORMAT_CAPABILITIES, Capability as FormatCapabilities,
};

/// Publish one complete export. The folder must allow staging and renaming.
/// Other hard links retain the previous contents. Sheets are replaced individually.
pub fn write_export(
    path: impl AsRef<std::path::Path>,
    bytes: impl AsRef<[u8]>,
) -> std::io::Result<()> {
    let path = path.as_ref();
    // Existing Unix output streams (for example a CLI pipeline) cannot be
    // replaced by rename. Keep writing to the open endpoint without creating it.
    #[cfg(unix)]
    if let Ok(meta) = path.metadata() {
        use std::os::unix::fs::FileTypeExt as _;
        if meta.file_type().is_fifo() || meta.file_type().is_char_device() {
            use std::io::Write as _;
            return std::fs::OpenOptions::new()
                .write(true)
                .open(path)?
                .write_all(bytes.as_ref());
        }
    }
    write_export_checked(path, bytes.as_ref(), |_| Ok(()))
}

/// Craft checks the resolved destination before staging and again before replacement.
/// Only regular files are export targets. Never rename a file over a device or pipe.
pub fn write_export_checked(
    path: &std::path::Path,
    bytes: &[u8],
    check: impl Fn(&std::path::Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind, Write as _};
    craft_atomic::atomic_write_checked(
        path,
        |file| file.write_all(bytes),
        |target| {
            check(target)?;
            match std::fs::symlink_metadata(target) {
                Ok(meta) if meta.is_file() => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
                Ok(_) => Err(Error::new(
                    ErrorKind::InvalidInput,
                    "export requires a regular file",
                )),
            }
        },
    )
}

/// Serialize a Stencil document through the shared writer registry.
///
/// The adapter owns the product-specific document-to-scene mapping; format
/// selection and codec behavior are delegated to craft-file-import.
pub fn write_document(doc: &Document, extension: &str, dpi: f64) -> Result<Vec<u8>, ImportError> {
    let name = format!("output.{extension}");
    let extension = extension.to_ascii_lowercase();
    let writer = craft_file_import::write::writer_format_for_extension(&extension)
        .ok_or_else(|| bad(&name, "unsupported output extension"))?;
    match writer {
        craft_file_import::write::WriteFormat::Png
        | craft_file_import::write::WriteFormat::Jpeg => {
            let pixels = crate::render(doc, dpi).map_err(|e| bad(&name, e))?;
            craft_file_import::write::write_raster_with_dpi(
                &extension,
                pixels.width(),
                pixels.height(),
                pixels.as_raw(),
                90,
                Some((dpi as f32, dpi as f32)),
            )
            .map_err(|e| bad(&name, e))
        }
        _ => {
            doc.validate().map_err(|e| bad(&name, e))?;
            let scene = output_scene(doc, writer).map_err(|e| bad(&name, e))?;
            craft_file_import::write::write_vector(&extension, &scene).map_err(|e| bad(&name, e))
        }
    }
}

fn output_scene(
    doc: &Document,
    format: craft_file_import::write::WriteFormat,
) -> Result<craft_file_import::write::OutputScene, ImportError> {
    let board = (doc.board.width_mm, doc.board.height_mm);
    if !(board.0.is_finite() && board.1.is_finite() && board.0 > 0.0 && board.1 > 0.0) {
        return Err(bad(
            "export",
            "board dimensions must be finite and positive",
        ));
    }
    let svg_bounds = doc
        .operations
        .iter()
        .filter(|o| o.visible && !o.kind.is_guide())
        .flat_map(|o| {
            o.members
                .iter()
                .filter_map(|id| doc.get_shape(*id).filter(|s| !s.hidden))
                .filter_map(|s| s.bounds())
        })
        .fold(
            kurbo::Rect::new(0.0, 0.0, board.0, board.1),
            |bounds, layer| bounds.union(layer),
        );
    let svg = matches!(
        format,
        craft_file_import::write::WriteFormat::Svg | craft_file_import::write::WriteFormat::Svgz
    );
    let (width_mm, height_mm, view_box) = if svg {
        (
            svg_bounds.width(),
            svg_bounds.height(),
            [
                svg_bounds.x0,
                svg_bounds.y0,
                svg_bounds.width(),
                svg_bounds.height(),
            ],
        )
    } else {
        (board.0, board.1, [0.0, 0.0, board.0, board.1])
    };
    let mut layers = Vec::new();
    let mut mapped = vec![None; doc.operations.len()];
    let mut used_dxf_names = std::collections::HashSet::new();
    for (source_index, op) in doc
        .operations
        .iter()
        .enumerate()
        .filter(|(_, op)| !op.kind.is_guide())
    {
        let style = Some(&op.kind);
        mapped[source_index] = Some(layers.len());
        let base_dxf = layer_name(&op.name);
        let dxf_name = if used_dxf_names.insert(base_dxf.clone()) {
            base_dxf
        } else {
            let mut suffix = 2usize;
            loop {
                let candidate = format!("{base_dxf}-{suffix}");
                if used_dxf_names.insert(candidate.clone()) {
                    break candidate;
                }
                suffix = suffix.saturating_add(1);
            }
        };
        layers.push(craft_file_import::write::OutputLayer {
            name: op.name.clone(),
            dxf_name,
            visible: op.visible,
            dxf_color_index: layer_color(style) as u8,
            class: Some(class_for(style).into()),
            data_kind: Some(op.kind.kind_name().into()),
        });
    }
    let mut paths = Vec::new();
    for (op_index, op) in doc
        .operations
        .iter()
        .enumerate()
        .filter(|(_, op)| !op.kind.is_guide())
    {
        let Some(output_layer) = mapped.get(op_index).copied().flatten() else {
            continue;
        };
        let style = Some(&op.kind);
        for id in &op.members {
            let Some(shape) = doc.get_shape(*id).filter(|shape| !shape.hidden) else {
                continue;
            };
            let color_rgb = color_for(style);
            let pdf = format == craft_file_import::write::WriteFormat::Pdf;
            let dxf = format == craft_file_import::write::WriteFormat::Dxf;
            paths.push(craft_file_import::write::OutputPath {
                path: if pdf {
                    shape.path.clone()
                } else {
                    shape.cut_path().into_owned()
                },
                layer: output_layer,
                color_rgb,
                stroke_width_mm: if pdf {
                    0.25
                } else if matches!(style, Some(OperationKind::Cut)) {
                    0.3
                } else {
                    0.2
                },
                class: Some(class_for(style).into()),
                data_kind: Some(op.kind.kind_name().into()),
                close_open_contours: dxf && matches!(style, Some(OperationKind::Cut)),
                fill_rgb: None,
            });
        }
    }
    let images = if format == craft_file_import::write::WriteFormat::Pdf {
        let mut out = Vec::with_capacity(doc.images.len());
        for image in &doc.images {
            let (pixels, [x, y, width, height]) =
                stencilcraft_raster::burn_pixels(image).map_err(|e| bad("pdf", e))?;
            out.push(craft_file_import::write::OutputImage {
                x,
                y,
                width,
                height,
                width_px: pixels.width(),
                height_px: pixels.height(),
                rgba: pixels.into_raw(),
            });
        }
        out
    } else {
        Vec::new()
    };
    Ok(craft_file_import::write::OutputScene {
        width_mm,
        height_mm,
        view_box,
        layers,
        paths,
        images,
    })
}

fn layer_color(kind: Option<&OperationKind>) -> i32 {
    match kind {
        Some(OperationKind::Engrave) => 5,
        _ => 1,
    }
}

fn class_for(kind: Option<&OperationKind>) -> &'static str {
    match kind {
        Some(OperationKind::Engrave) => "stencilcraft-engrave",
        _ => "stencilcraft-cut",
    }
}

fn color_for(kind: Option<&OperationKind>) -> [u8; 3] {
    match kind {
        Some(OperationKind::Engrave) => [45, 108, 223],
        _ => [192, 57, 43],
    }
}

fn layer_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("STENCILCRAFT-{}", cleaned.to_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn stream_export_keeps_the_device_and_checked_exports_refuse_it() {
        use std::os::unix::fs::FileTypeExt as _;
        let null = std::path::Path::new("/dev/null");
        write_export(null, b"stream").unwrap();
        assert!(write_export_checked(null, b"data", |_| Ok(())).is_err());
        assert!(null.metadata().unwrap().file_type().is_char_device());
    }

    #[test]
    fn shared_registry_writes_and_reads() {
        assert!(FORMAT_CAPABILITIES.iter().any(|capability| {
            capability.format == crate::Format::Pdf
                && capability
                    .detected_formats
                    .contains(&craft_file_import::DetectedFormat::Pdf)
        }));
        let mut doc = Document::default();
        let mut path = kurbo::BezPath::new();
        path.move_to((1.0, 1.0));
        path.line_to((9.0, 1.0));
        path.line_to((9.0, 9.0));
        path.close_path();
        let shape = doc.push_shape(0, path).unwrap();
        doc.operations.push(stencilcraft_doc::Operation {
            id: 1,
            name: "cut".to_string(),
            kind: stencilcraft_doc::OperationKind::Cut,
            settings: Default::default(),
            color: None,
            visible: true,
            locked: false,
            members: vec![shape.id],
            icon: None,
        });
        for ext in ["svg", "dxf", "pdf", "png", "jpg"] {
            let bytes = write_document(&doc, ext, 72.0).unwrap();
            let back =
                crate::import_bytes(&bytes, &format!("x.{ext}"), &Default::default()).unwrap();
            if ["svg", "dxf", "pdf"].contains(&ext) {
                assert_eq!(back.shape_count(), 1, "{ext}");
            } else {
                assert_eq!(back.images.len(), 1, "{ext}");
            }
        }
        assert!(craft_file_import::write::writer_format_for_extension("eps").is_none());
    }

    #[test]
    fn export_skips_hidden_shapes_deduplicates_dxf_layers_and_embeds_pdf_images() {
        let mut doc = Document::default();
        let mut rect = kurbo::BezPath::new();
        rect.move_to((5.0, 5.0));
        rect.line_to((25.0, 5.0));
        rect.line_to((25.0, 25.0));
        rect.line_to((5.0, 25.0));
        rect.close_path();
        let visible_id = doc.push_shape(0, rect.clone()).unwrap().id;
        let mut far = kurbo::BezPath::new();
        far.move_to((400.0, 400.0));
        far.line_to((420.0, 400.0));
        far.line_to((420.0, 420.0));
        far.close_path();
        let hidden_id = doc.push_shape(0, far).unwrap().id;
        doc.get_shape_mut(hidden_id).unwrap().hidden = true;
        doc.operations = vec![
            stencilcraft_doc::Operation {
                id: 1,
                name: "Cut 1".into(),
                kind: OperationKind::Cut,
                settings: Default::default(),
                color: None,
                visible: true,
                locked: false,
                members: vec![visible_id, hidden_id],
                icon: None,
            },
            stencilcraft_doc::Operation {
                id: 2,
                name: "Cut-1".into(),
                kind: OperationKind::Cut,
                settings: Default::default(),
                color: None,
                visible: true,
                locked: false,
                members: vec![visible_id],
                icon: None,
            },
        ];
        // Hidden shape far outside board must not expand SVG viewBox.
        let svg = String::from_utf8(write_document(&doc, "svg", 300.0).unwrap()).unwrap();
        assert!(
            !svg.contains("420"),
            "hidden shape expanded svg bounds: {svg}"
        );

        // Colliding sanitized DXF layer names get distinct suffixes.
        let dxf = String::from_utf8(write_document(&doc, "dxf", 300.0).unwrap()).unwrap();
        assert!(dxf.contains("STENCILCRAFT-CUT-1"));
        assert!(dxf.contains("STENCILCRAFT-CUT-1-2"));

        // Placed images embed into PDF output.
        let pixels = craft_raster_codecs::common::Pixels::from_pixel(
            8,
            8,
            craft_raster_codecs::common::Pixel([10, 20, 30, 255]),
        );
        let placed = stencilcraft_raster::place(&pixels, "photo", 100.0).unwrap();
        doc.push_image(placed).unwrap();
        let pdf = write_document(&doc, "pdf", 300.0).unwrap();
        assert!(
            String::from_utf8_lossy(&pdf).contains("/Subtype/Image"),
            "PDF export must embed placed images"
        );
    }
}

#[cfg(test)]
mod dxf_tests;
