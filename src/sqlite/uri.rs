//! File URI construction for an owned immutable snapshot path.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Encode bytes rather than UTF-8 text. The caller must separately verify that
/// the path names its owned canonical snapshot; this helper grants no access.
pub(super) fn immutable_file_uri(path: &Path) -> Result<CString, &'static str> {
    let bytes = path.as_os_str().as_bytes();
    if !path.is_absolute() || bytes.contains(&0) {
        return Err("invalid SQLite snapshot path");
    }
    let mut uri = Vec::with_capacity(bytes.len() + 32);
    uri.extend_from_slice(b"file:");
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            uri.push(b);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            uri.push(b'%');
            uri.push(HEX[(b >> 4) as usize]);
            uri.push(HEX[(b & 15) as usize]);
        }
    }
    uri.extend_from_slice(b"?mode=ro&immutable=1");
    CString::new(uri).map_err(|_| "invalid SQLite snapshot URI")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    #[test]
    fn escapes_query_fragment_percent_and_non_utf8_bytes() {
        let path = OsString::from_vec(b"/tmp/a ?#%\xff.db".to_vec());
        assert_eq!(
            immutable_file_uri(Path::new(&path)).unwrap().to_bytes(),
            b"file:/tmp/a%20%3F%23%25%FF.db?mode=ro&immutable=1"
        );
        assert!(immutable_file_uri(Path::new("relative.db")).is_err());
    }
}
