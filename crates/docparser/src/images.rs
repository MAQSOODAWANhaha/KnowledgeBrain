//! Persist inline / remote images as `objects/{sha256}` and rewrite Markdown.

use crate::{ImageRef, ReadResult};

pub fn rewrite_inline(result: &ReadResult) -> (String, Vec<(String, Vec<u8>)>) {
    let mut md = result.markdown.clone();
    let mut blobs = Vec::new();
    for img in &result.images {
        if img.data.is_empty() {
            continue;
        }
        let hash = platform::sha256_hex(&img.data);
        let key = format!("objects/{hash}");
        replace_ref(&mut md, img, &key);
        blobs.push((hash, img.data.clone()));
    }
    (md, blobs)
}

const MAX_REMOTE_IMAGES: usize = 8;

pub async fn rewrite_images(result: &ReadResult) -> (String, Vec<(String, Vec<u8>)>) {
    let (mut md, mut blobs) = rewrite_inline(result);
    let candidates = remote_image_candidates(&md);
    if candidates.len() > MAX_REMOTE_IMAGES {
        tracing::warn!(
            cap = MAX_REMOTE_IMAGES,
            skipped = candidates.len() - MAX_REMOTE_IMAGES,
            "image rewrite cap"
        );
    }
    for url in candidates.into_iter().take(MAX_REMOTE_IMAGES) {
        match fetch_image(&url).await {
            Ok(data) if !data.is_empty() => {
                let hash = platform::sha256_hex(&data);
                let key = format!("objects/{hash}");
                md = md.replace(&url, &key);
                blobs.push((hash, data));
            }
            Ok(_) => {
                tracing::warn!(url = %url, "image rewrite skipped empty body");
            }
            Err(e) => {
                tracing::warn!(url = %url, error = %e, "image rewrite failed");
            }
        }
    }
    (md, blobs)
}

/// Evidence-aware persistence preparation. Every advertised or displayed image
/// must resolve, and all exact parser offsets are remapped with each edit.
pub async fn rewrite_images_with_contract(
    result: &ReadResult,
) -> Result<
    (
        String,
        Vec<(String, Vec<u8>)>,
        Option<crate::SourceContract>,
    ),
    crate::ConvertError,
> {
    use std::collections::BTreeMap;
    let mut contract = crate::parse_source_contract(result)?;
    let mut markdown = result.markdown.clone();
    let mut payloads = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    for image in &result.images {
        let data = if !image.data.is_empty() {
            image.data.clone()
        } else if image.storage_key.starts_with("https://")
            || image.storage_key.starts_with("http://")
        {
            fetch_image(&image.storage_key)
                .await
                .map_err(|_| crate::ConvertError("required image could not be fetched".into()))?
        } else {
            return Err(crate::ConvertError("required image has no payload".into()));
        };
        if data.is_empty() {
            return Err(crate::ConvertError(
                "required image payload is empty".into(),
            ));
        }
        let hash = platform::sha256_hex(&data);
        let key = format!("objects/{hash}");
        payloads.insert(hash, data);
        let nested = format!("images/{}", image.filename);
        for alias in [&image.original_ref, &image.storage_key, &nested] {
            if alias.is_empty() || alias == "images/" {
                continue;
            }
            if aliases
                .insert(alias.clone(), key.clone())
                .is_some_and(|previous| previous != key)
            {
                return Err(crate::ConvertError("conflicting image identities".into()));
            }
        }
    }
    // Longer aliases first so an overlapping basename cannot split a URL.
    let mut aliases: Vec<_> = aliases.into_iter().collect();
    aliases.sort_by_key(|(alias, _)| std::cmp::Reverse(alias.len()));
    for (from, to) in aliases {
        replace_mapped(&mut markdown, &mut contract, &from, &to)?;
    }
    let mut remote = Vec::new();
    for reference in markdown_image_refs(&markdown) {
        if let Some(hash) = reference.strip_prefix("objects/") {
            if !payloads.contains_key(hash) {
                return Err(crate::ConvertError(
                    "rewritten image has no verified original payload".into(),
                ));
            }
            continue;
        }
        if !(reference.starts_with("https://") || reference.starts_with("http://")) {
            return Err(crate::ConvertError(
                "unresolved required image reference".into(),
            ));
        }
        if !remote.contains(&reference) {
            remote.push(reference);
        }
    }
    if remote.len() > MAX_REMOTE_IMAGES {
        return Err(crate::ConvertError(
            "required remote images exceed persistence budget".into(),
        ));
    }
    for reference in remote {
        let data = fetch_image(&reference).await.map_err(|_| {
            crate::ConvertError("required remote image could not be fetched".into())
        })?;
        if data.is_empty() {
            return Err(crate::ConvertError(
                "required remote image payload is empty".into(),
            ));
        }
        let hash = platform::sha256_hex(&data);
        replace_mapped(
            &mut markdown,
            &mut contract,
            &reference,
            &format!("objects/{hash}"),
        )?;
        payloads.insert(hash, data);
    }
    Ok((markdown, payloads.into_iter().collect(), contract))
}

fn replace_mapped(
    markdown: &mut String,
    contract: &mut Option<crate::SourceContract>,
    from: &str,
    to: &str,
) -> Result<(), crate::ConvertError> {
    if let Some(contract) = contract {
        contract.replace_rendered(markdown, from, to)?;
    } else {
        *markdown = markdown.replace(from, to);
    }
    Ok(())
}

/// Byte ranges of inline image destinations in their rendered page.
pub(crate) fn markdown_image_targets(markdown: &str) -> Vec<std::ops::Range<usize>> {
    let mut refs = Vec::new();
    let mut cursor = 0;
    while let Some(relative) = markdown[cursor..].find("![") {
        let label = cursor + relative + 2;
        let Some(relative) = markdown[label..].find("](") else {
            break;
        };
        let target = label + relative + 2;
        let Some(relative) = markdown[target..].find(')') else {
            break;
        };
        let end = target + relative;
        refs.push(target..end);
        cursor = end + 1;
    }
    refs
}

fn markdown_image_refs(markdown: &str) -> Vec<String> {
    markdown_image_targets(markdown)
        .into_iter()
        .map(|range| markdown[range].to_owned())
        .collect()
}

fn remote_image_candidates(md: &str) -> Vec<String> {
    remote_urls(md)
        .into_iter()
        .filter(|url| looks_like_image_url(url) && !platform::url_blocked(url))
        .collect()
}

fn replace_ref(md: &mut String, img: &ImageRef, key: &str) {
    if !img.original_ref.is_empty() {
        *md = md.replace(&img.original_ref, key);
    }
    if !img.storage_key.is_empty() && img.storage_key != img.original_ref {
        *md = md.replace(&img.storage_key, key);
    }
    if !img.filename.is_empty() {
        let nested = format!("images/{}", img.filename);
        if md.contains(&nested) {
            *md = md.replace(&nested, key);
        }
    }
}

fn looks_like_image_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".gif")
        || lower.ends_with(".webp")
        || lower.ends_with(".svg")
        || lower.ends_with(".bmp")
}

fn remote_urls(md: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = md;
    while let Some(i) = rest.find("](") {
        let after = &rest[i + 2..];
        if let Some(end) = after.find(')') {
            let url = &after[..end];
            if url.starts_with("http://") || url.starts_with("https://") {
                out.push(url.to_string());
            }
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    out
}

fn max_bytes() -> usize {
    std::env::var("MAX_FILE_SIZE_MB")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(50)
        * 1024
        * 1024
}

fn join_redirect(current: &str, location: &str) -> Result<String, String> {
    if location.starts_with("http://") || location.starts_with("https://") {
        return Ok(location.to_string());
    }
    let base = reqwest::Url::parse(current).map_err(|e| e.to_string())?;
    Ok(base.join(location).map_err(|e| e.to_string())?.to_string())
}

async fn fetch_image(url: &str) -> Result<Vec<u8>, String> {
    if platform::url_blocked(url) {
        return Err("url failed SSRF check".into());
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let mut current = url.to_string();
    for _ in 0..=3 {
        if platform::url_blocked(&current) {
            return Err("url failed SSRF check".into());
        }
        let resp = client
            .get(&current)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if resp.status().is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| "redirect without location".to_string())?;
            current = join_redirect(&current, loc)?;
            continue;
        }
        if !resp.status().is_success() {
            return Err(format!("image fetch {}", resp.status()));
        }
        if let Some(len) = resp.content_length()
            && len as usize > max_bytes()
        {
            return Err("image exceeds MAX_FILE_SIZE_MB".into());
        }
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        if bytes.len() > max_bytes() {
            return Err("image exceeds MAX_FILE_SIZE_MB".into());
        }
        return Ok(bytes.to_vec());
    }
    Err("too many redirects".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ImageRef;

    #[test]
    fn inline_rewrites_to_objects_key() {
        let data = b"PNGDATA".to_vec();
        let r = ReadResult {
            markdown: "see ![p](images/p.png)".into(),
            images: vec![ImageRef {
                filename: "p.png".into(),
                original_ref: "images/p.png".into(),
                data,
                ..ImageRef::default()
            }],
            ..ReadResult::default()
        };
        let (md, blobs) = rewrite_inline(&r);
        assert_eq!(blobs.len(), 1);
        let key = format!("objects/{}", blobs[0].0);
        assert!(md.contains(&key), "{md}");
        assert!(!md.contains("images/p.png"));
        assert_eq!(blobs[0].0, platform::sha256_hex(b"PNGDATA"));
    }

    #[test]
    fn redirect_to_loopback_is_blocked() {
        let next =
            join_redirect("https://example.com/a.png", "http://127.0.0.1/secret.png").unwrap();
        assert!(platform::url_blocked(&next));
        let rel = join_redirect("https://example.com/dir/a.png", "../b.png").unwrap();
        assert_eq!(rel, "https://example.com/b.png");
    }

    #[tokio::test]
    async fn non_image_http_link_is_not_fetched() {
        let r = ReadResult {
            markdown: "[手册](https://example.com/docs/guide)".into(),
            ..ReadResult::default()
        };
        let (md, blobs) = rewrite_images(&r).await;
        assert!(md.contains("https://example.com/docs/guide"));
        assert!(blobs.is_empty());
    }

    #[tokio::test]
    async fn blocked_remote_image_stays() {
        let r = ReadResult {
            markdown: "![x](http://127.0.0.1/secret.png)".into(),
            ..ReadResult::default()
        };
        let (md, blobs) = rewrite_images(&r).await;
        assert!(md.contains("http://127.0.0.1/secret.png"));
        assert!(blobs.is_empty());
    }

    #[test]
    fn remote_image_candidates_cap_counts_attempts() {
        let mut md = String::new();
        for i in 0..10 {
            md.push_str(&format!("![n](https://cdn.example/p{i}.png)\n"));
        }
        md.push_str("[手册](https://example.com/docs/guide)\n");
        md.push_str("![x](http://127.0.0.1/secret.png)\n");
        let c = remote_image_candidates(&md);
        assert_eq!(c.len(), 10, "{c:?}");
        assert!(c.iter().all(|u| u.contains("cdn.example")));
        assert_eq!(c.into_iter().take(MAX_REMOTE_IMAGES).count(), 8);
    }
}
