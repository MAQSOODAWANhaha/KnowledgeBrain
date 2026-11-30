//! Decode self-hosted Paddle output by physical page before image names are rewritten.
use crate::{
    ConvertError, ImageRef, ReadResult, RenderedSpan, SourceCompleteness, SourceContract,
    SourcePage, SourceUnitIdentity, StructuredSourceLocator, StructuredSourceUnit,
    StructuredSourceUnitKind,
};
use base64::Engine;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize)]
struct Page {
    markdown: Markdown,
    #[serde(default, rename = "prunedResult")]
    layout: serde_json::Value,
}

#[derive(Deserialize)]
struct Markdown {
    #[serde(default)]
    text: String,
    #[serde(default)]
    images: BTreeMap<String, String>,
}

fn invalid(reason: &str) -> ConvertError {
    ConvertError(format!("Paddle layout: {reason}"))
}

fn push_unit(
    parsed: &mut ReadResult,
    contract: &mut SourceContract,
    page: &mut SourcePage,
    unit: StructuredSourceUnit,
    spans: Vec<RenderedSpan>,
    page_region: Option<crate::PageRegion>,
) {
    page.unit_ids.push(unit.key.clone());
    if matches!(unit.locator, StructuredSourceLocator::Image { .. }) {
        page.image_unit_ids.push(unit.key.clone());
    }
    contract.units.push(SourceUnitIdentity {
        unit_id: unit.key.clone(),
        ordinal: unit.ordinal,
        kind: unit.kind.clone(),
        text_sha256: platform::sha256_hex(unit.text.as_bytes()),
        grid_sha256: None,
        section_id: None,
        parent_section_id: None,
        heading_level: None,
        heading_path: String::new(),
        physical_locator: Some(unit.locator.clone()),
        physical_path: None,
        page_region,
        physical_locator_unavailable_reason: None,
        rendered_spans: spans,
        completeness: SourceCompleteness::Complete,
        reasons: vec![],
        table_id: None,
        header_cells: vec![],
    });
    parsed.structured_source_units.push(unit);
}

/// The service aligns blocks with its rendered page. Ambiguous or transformed block
/// text retains the page locator; a box alone cannot identify the cited words.
fn mapped_regions(
    layout: &serde_json::Value,
    body: &str,
) -> Vec<(std::ops::Range<usize>, crate::PageRegion)> {
    let (Some(width), Some(height), Some(blocks)) = (
        layout["width"].as_f64(),
        layout["height"].as_f64(),
        layout["parsing_res_list"].as_array(),
    ) else {
        return vec![];
    };
    if width <= 0.0 || height <= 0.0 {
        return vec![];
    }
    let mut counts = BTreeMap::new();
    for text in blocks.iter().filter_map(|b| b["block_content"].as_str()) {
        *counts.entry(text.trim()).or_insert(0usize) += 1;
    }
    blocks
        .iter()
        .filter_map(|block| {
            let text = block["block_content"].as_str()?.trim();
            if text.is_empty() || counts.get(text) != Some(&1) {
                return None;
            }
            let mut matches = body.match_indices(text);
            let (at, _) = matches.next()?;
            if matches.next().is_some() {
                return None;
            }
            let [l, t, r, b] = block["block_bbox"].as_array()?.as_slice() else {
                return None;
            };
            let region = crate::PageRegion {
                left: l.as_f64()? / width,
                top: t.as_f64()? / height,
                right: r.as_f64()? / width,
                bottom: b.as_f64()? / height,
            };
            region.valid().then_some((at..at + text.len(), region))
        })
        .collect()
}

pub(super) fn read_pages(
    name: &str,
    bytes: &[u8],
    pages: serde_json::Value,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ReadResult, ConvertError> {
    let serde_json::Value::Array(pages) = pages else {
        return Err(invalid("missing pages"));
    };
    if pages.is_empty() {
        return Err(invalid("missing pages"));
    }
    let pdf = if name.to_ascii_lowercase().ends_with(".pdf") {
        Some(
            lopdf::Document::load_mem(bytes)
                .map_err(|_| invalid("cannot verify original PDF page count"))?,
        )
    } else {
        None
    };
    let physical = pdf.as_ref().map(|doc| doc.get_pages());
    if physical.as_ref().map_or(1, BTreeMap::len) != pages.len() {
        return Err(invalid("response page count differs from the original"));
    }
    let mut parsed = ReadResult::default();
    let mut contract = SourceContract {
        schema_version: 2,
        document_revision: platform::sha256_hex(bytes),
        parser_version: "paddle-layout-pages-v1".into(),
        markdown_sha256: String::new(),
        units: vec![],
        page_manifest: vec![],
        table_continuations: vec![],
        glyph_normalizations: vec![],
    };
    for (i, value) in pages.into_iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(ConvertError("cancelled".into()));
        }
        let Page { markdown, layout } =
            serde_json::from_value(value).map_err(|_| invalid("invalid page payload"))?;
        let page_ordinal = u32::try_from(i).map_err(|_| invalid("page index overflow"))?;
        if layout
            .get("page_index")
            .filter(|v| !v.is_null())
            .is_some_and(|v| v.as_u64() != Some(i as u64))
        {
            return Err(invalid("response page order differs from the original"));
        }
        let has_text = !markdown.text.trim().is_empty();
        if !has_text && markdown.images.is_empty() {
            let blank = pdf
                .as_ref()
                .zip(physical.as_ref())
                .and_then(|(doc, ids)| doc.get_page_content(*ids.get(&(page_ordinal + 1))?).ok())
                .is_some_and(|stream| stream.iter().all(u8::is_ascii_whitespace));
            if !blank {
                return Err(invalid(&format!("no readable content on page {}", i + 1)));
            }
        }
        let mut page = SourcePage {
            page_ordinal,
            classification: (if has_text {
                "text"
            } else if markdown.images.is_empty() {
                "blank"
            } else {
                "scanned"
            })
            .into(),
            unit_ids: vec![],
            image_unit_ids: vec![],
        };
        let mut body = markdown.text;
        let mut images = Vec::new();
        let targets = crate::images::markdown_image_targets(&body);
        let mut aliases = BTreeMap::new();
        for (ordinal, (path, encoded)) in markdown.images.into_iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(ConvertError("cancelled".into()));
            }
            let encoded = if encoded.starts_with("data:") {
                encoded
                    .split_once(";base64,")
                    .ok_or_else(|| invalid("invalid image data URI"))?
                    .1
            } else {
                &encoded
            };
            let data = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|_| invalid("invalid image encoding"))?;
            let format = image::guess_format(&data).map_err(|_| invalid("invalid image format"))?;
            let (width, height) =
                image::ImageReader::with_format(std::io::Cursor::new(&data), format)
                    .into_dimensions()
                    .map_err(|_| invalid("invalid image dimensions"))?;
            let filename = format!(
                "paddle-{i}-{ordinal}.{}",
                format
                    .extensions_str()
                    .first()
                    .ok_or_else(|| invalid("unknown image type"))?
            );
            let reference = format!("images/{filename}");
            aliases.insert(path, (reference.clone(), false));
            let media_type = format.to_mime_type().to_owned();
            parsed.images.push(ImageRef {
                original_ref: reference.clone(),
                filename,
                mime_type: media_type.clone(),
                storage_key: String::new(),
                data,
            });
            images.push((reference, width, height, media_type));
        }
        // Resolve against this page's dictionary once, even when two pages use the same path.
        for range in targets.into_iter().rev() {
            let (reference, used) = aliases
                .get_mut(&body[range.clone()])
                .ok_or_else(|| invalid("page image is missing its payload"))?;
            body.replace_range(range, reference);
            *used = true;
        }
        for (reference, used) in aliases.values() {
            if !used {
                body.push_str(&format!("\n\n![image]({reference})"));
            }
        }
        if !parsed.markdown.is_empty() && !body.is_empty() {
            parsed.markdown.push_str("\n\n");
        }
        let start = parsed.markdown.len();
        parsed.markdown.push_str(&body);
        let span = if body.is_empty() {
            vec![]
        } else {
            vec![RenderedSpan {
                start_byte: start,
                end_byte: parsed.markdown.len(),
            }]
        };
        let unit = StructuredSourceUnit {
            key: format!("page:{i}"),
            ordinal: parsed.structured_source_units.len() as u32,
            kind: StructuredSourceUnitKind::Section,
            text: body.clone(),
            grid: None,
            locator: StructuredSourceLocator::Page {
                page_ordinal,
                left: None,
                top: None,
                right: None,
                bottom: None,
            },
        };
        let page_locator = unit.locator.clone();
        push_unit(&mut parsed, &mut contract, &mut page, unit, span, None);
        for (ordinal, (range, region)) in mapped_regions(&layout, &body).into_iter().enumerate() {
            let spans = vec![RenderedSpan {
                start_byte: start + range.start,
                end_byte: start + range.end,
            }];
            let unit = StructuredSourceUnit {
                key: format!("page:{i}:block:{ordinal}"),
                ordinal: parsed.structured_source_units.len() as u32,
                kind: StructuredSourceUnitKind::Section,
                text: body[range].to_owned(),
                grid: None,
                locator: page_locator.clone(),
            };
            push_unit(
                &mut parsed,
                &mut contract,
                &mut page,
                unit,
                spans,
                Some(region),
            );
        }
        for (ordinal, (original_ref, width, height, media_type)) in images.into_iter().enumerate() {
            let marker = format!("]({original_ref})");
            let spans = body
                .match_indices(&marker)
                .map(|(at, _)| RenderedSpan {
                    start_byte: start + at + 2,
                    end_byte: start + at + 2 + original_ref.len(),
                })
                .collect();
            let unit = StructuredSourceUnit {
                key: format!("page:{i}:image:{ordinal}"),
                ordinal: parsed.structured_source_units.len() as u32,
                kind: StructuredSourceUnitKind::ImageRegion,
                text: String::new(),
                grid: None,
                locator: StructuredSourceLocator::Image {
                    original_ref,
                    width,
                    height,
                    media_type,
                    page_ordinal: Some(page_ordinal),
                    compound_parent: None,
                    left: None,
                    top: None,
                    right: None,
                    bottom: None,
                },
            };
            push_unit(&mut parsed, &mut contract, &mut page, unit, spans, None);
        }
        contract.page_manifest.push(page);
    }
    contract.markdown_sha256 = platform::sha256_hex(parsed.markdown.as_bytes());
    contract.validate(&parsed)?;
    parsed.metadata.insert(
        "source_contract".into(),
        serde_json::to_string(&contract).map_err(|_| invalid("invalid source manifest"))?,
    );
    parsed
        .metadata
        .insert("parser".into(), "paddleocr_vl".into());
    Ok(parsed)
}
