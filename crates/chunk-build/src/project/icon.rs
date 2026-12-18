//! The optional server list icon at the project root.

use std::{fs, io, path::Path};

use base64::{Engine, engine::general_purpose::STANDARD};
use chunk_contract::{FAVICON_PREFIX, MAX_ICON_BYTES};

use super::{invalid, require_file};

/// `server-icon.png` in `root` as the data URL a server list status carries, if the project has one.
pub(super) fn read(root: &Path) -> io::Result<Option<String>> {
    let path = root.join("server-icon.png");
    if matches!(fs::symlink_metadata(&path), Err(error) if error.kind() == io::ErrorKind::NotFound) {
        return Ok(None);
    }
    require_file(&path)?;
    let too_large = || invalid(&path, "the server icon must be at most 12 KiB");
    if fs::metadata(&path)?.len() > MAX_ICON_BYTES as u64 {
        return Err(too_large());
    }
    let png = crate::read_limited(&path, MAX_ICON_BYTES as u64).map_err(|error| invalid(&path, error))?;
    if !png.starts_with(b"\x89PNG\r\n\x1a\n") || png.get(12..16) != Some(b"IHDR".as_slice()) {
        return Err(invalid(&path, "the server icon must be a PNG"));
    }
    // The IHDR chunk's width and height.
    if png.get(16..24) != Some([0, 0, 0, 64, 0, 0, 0, 64].as_slice()) {
        return Err(invalid(&path, "the server icon must be 64x64 pixels"));
    }
    Ok(Some(format!("{FAVICON_PREFIX}{}", STANDARD.encode(png))))
}
