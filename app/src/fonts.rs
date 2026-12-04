//! gg sans and gg mono, fetched at runtime from the official asset host with the pinned hashes, as
//! the official client loads them. Decoded fonts are cached on disk; nothing is bundled.

use anyhow::{Context, Result};
use dc_proto::pin;
use std::path::PathBuf;

/// `design/tokens/font-faces.json`, the essential upright UI weights required before the first paint (`gg sans`).
const CORE_FACES: [&str; 4] = [
    "66d715454104d24e", // gg sans 400
    "b272b33815319bae", // gg sans 500
    "2df2c3ff74408972", // gg sans 600
    "189422196a4f8b53", // gg sans 700
];

/// Italic, extra-bold, monospace, and display faces registered right after the first frame (and refreshed onto the
/// window once loaded) so initial cold/warm paint is unblocked.
const DEFERRED_FACES: [&str; 10] = [
    "dd24010f3cf7def7", // gg sans 400 italic
    "6a1346ad3821ff3c", // gg sans 500 italic
    "d5d789aeb6282532", // gg sans 600 italic
    "ce3b8055f5114434", // gg sans 700 italic
    "b2fdbe507d6ce9ef", // gg sans 800
    "03dcf979852e8b8e", // gg sans 800 italic
    "249d0a057895c668", // gg mono 400
    "45efa6936fdfb918", // gg mono 700
    "404896f5b47121de", // ABC Ginto Discord Nord 700 italic (the Nitro page headings)
    "f83f3e7b5185847e", // ABC Ginto Discord Nord 700 upright (the Discover hero)
];

/// Faces read so far and their bytes, all of which the text system keeps for as long as the app runs.
static LOADED_FACES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static LOADED_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn note_loaded(faces: &[Vec<u8>]) {
    use std::sync::atomic::Ordering::Relaxed;
    LOADED_FACES.fetch_add(faces.len(), Relaxed);
    LOADED_BYTES.fetch_add(faces.iter().map(Vec::len).sum(), Relaxed);
}

/// The faces read so far, for the memory report.
pub(crate) fn loaded_size() -> crate::mem_size::Size {
    use std::sync::atomic::Ordering::Relaxed;
    crate::mem_size::Size {
        items: LOADED_FACES.load(Relaxed),
        bytes: LOADED_BYTES.load(Relaxed),
    }
}

pub(crate) fn cache_dir() -> Result<PathBuf> {
    let dir = crate::storage::data_dir()
        .context("LOCALAPPDATA is not set")?
        .join("fonts");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

async fn face(client: &dc_http::Client, hash: &str) -> Result<Vec<u8>> {
    let cached = cache_dir()?.join(format!("{hash}.ttf"));
    if let Ok(bytes) = std::fs::read(&cached) {
        return Ok(bytes);
    }
    let url = format!("{}/assets/{hash}.woff2", pin::WEBAPP_ORIGIN);
    let compressed = client.fetch_public(&url).await?;
    let bytes = wuff::decompress_woff2(&compressed)
        .map_err(|error| anyhow::anyhow!("{hash}: {error:?}"))?;
    std::fs::write(&cached, &bytes)?;
    Ok(bytes)
}

fn load_cached_set(hashes: &[&str]) -> Option<Vec<Vec<u8>>> {
    let dir = crate::storage::data_dir()?.join("fonts");
    let mut faces = Vec::with_capacity(hashes.len());
    for hash in hashes {
        let bytes = std::fs::read(dir.join(format!("{hash}.ttf"))).ok()?;
        if bytes.is_empty() {
            return None;
        }
        faces.push(bytes);
    }
    note_loaded(&faces);
    Some(faces)
}

async fn load_set(client: &dc_http::Client, hashes: &[&str]) -> Result<Vec<Vec<u8>>> {
    let faces =
        futures_util::future::try_join_all(hashes.iter().map(|hash| face(client, hash))).await?;
    note_loaded(&faces);
    Ok(faces)
}

#[cfg_attr(not(feature = "capture"), allow(dead_code))]
pub fn load_cached() -> Option<Vec<Vec<u8>>> {
    let mut faces = load_cached_set(&CORE_FACES)?;
    faces.extend(load_cached_set(&DEFERRED_FACES)?);
    Some(faces)
}

#[cfg_attr(not(feature = "capture"), allow(dead_code))]
pub async fn load_all(client: &dc_http::Client) -> Result<Vec<Vec<u8>>> {
    let all: Vec<&str> = CORE_FACES
        .iter()
        .chain(DEFERRED_FACES.iter())
        .copied()
        .collect();
    load_set(client, &all).await
}

pub fn load_cached_core() -> Option<Vec<Vec<u8>>> {
    load_cached_set(&CORE_FACES)
}

pub async fn load_core(client: &dc_http::Client) -> Result<Vec<Vec<u8>>> {
    load_set(client, &CORE_FACES).await
}

#[cfg_attr(feature = "capture", allow(dead_code))]
pub fn load_cached_deferred() -> Option<Vec<Vec<u8>>> {
    load_cached_set(&DEFERRED_FACES)
}

#[cfg_attr(feature = "capture", allow(dead_code))]
pub async fn load_deferred(client: &dc_http::Client) -> Result<Vec<Vec<u8>>> {
    load_set(client, &DEFERRED_FACES).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_and_deferred_faces_cover_all_unique_faces() {
        let mut seen = std::collections::HashSet::new();
        for hash in CORE_FACES.iter().chain(DEFERRED_FACES.iter()) {
            assert!(seen.insert(*hash), "duplicate face hash: {hash}");
        }
        assert_eq!(seen.len(), CORE_FACES.len() + DEFERRED_FACES.len());
        assert_eq!(CORE_FACES.len(), 4);
        assert_eq!(DEFERRED_FACES.len(), 10);
        assert_eq!(seen.len(), 14);
    }
}
