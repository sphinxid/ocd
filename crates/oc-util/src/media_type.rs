//! `Media.detectMediaType` (`ai/src/media.ts`): a file's media type from its first bytes. Shared by the AI layer,
//! the tools and storage (the blob migrations sniff old blob files).

/// The media type of an ISO-BMFF (`ftyp`) file, shared by `detectMediaType` and core's `Mime.detect`: AVIF, HEIC,
/// QuickTime and M4A share MP4's container; the major brand tells them apart, and generic HEIF brands list
/// `avif`/`avis` among the compatible brands that follow the minor version.
pub fn iso_bmff_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return None;
    }
    let brand = &bytes[8..12];
    let box_end = (u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize).min(bytes.len());
    let compatible: Vec<&[u8]> =
        if box_end > 16 { (0..(box_end - 16) / 4).map(|i| &bytes[16 + i * 4..20 + i * 4]).collect() } else { vec![] };
    let generic = brand == b"mif1" || brand == b"msf1";
    if brand == b"avif" || brand == b"avis" || (generic && compatible.iter().any(|b| *b == b"avif" || *b == b"avis")) {
        return Some("image/avif");
    }
    if generic || [b"heic", b"heix", b"hevc", b"hevx"].iter().any(|b| brand == *b) {
        return Some("image/heic");
    }
    Some(match brand {
        b"qt  " => "video/quicktime",
        b"M4A " => "audio/mp4",
        _ => "video/mp4",
    })
}

pub fn detect_media_type(bytes: &[u8]) -> Option<&'static str> {
    let starts = |prefix: &[u8]| bytes.len() >= prefix.len() && &bytes[..prefix.len()] == prefix;
    if starts(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]) {
        return Some("image/png");
    }
    if starts(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if starts(&[0x47, 0x49, 0x46, 0x38]) {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" {
        if &bytes[8..12] == b"WEBP" {
            return Some("image/webp");
        }
        if &bytes[8..12] == b"WAVE" {
            return Some("audio/wav");
        }
        if &bytes[8..12] == b"AVI " {
            return Some("video/x-msvideo");
        }
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"FORM" && (&bytes[8..12] == b"AIFF" || &bytes[8..12] == b"AIFC") {
        return Some("audio/aiff");
    }
    if starts(&[0x25, 0x50, 0x44, 0x46]) {
        return Some("application/pdf");
    }
    if let Some(mime) = iso_bmff_media_type(bytes) {
        return Some(mime);
    }
    // EBML header; its DocType element (ID 0x4282) names WebM or Matroska within the first few dozen bytes.
    if starts(&[0x1a, 0x45, 0xdf, 0xa3]) {
        let window = &bytes[4.min(bytes.len())..64.min(bytes.len())];
        let doctype: &[u8] = b"\x42\x82\x88matroska";
        return Some(if window.windows(doctype.len()).any(|w| w == doctype) { "video/x-matroska" } else { "video/webm" });
    }
    // ID3v2 tag: "ID3" and a major version of 2 to 4.
    if starts(&[0x49, 0x44, 0x33]) && bytes.get(3).is_some_and(|v| (2..=4).contains(v)) {
        return Some("audio/mpeg");
    }
    if bytes.len() >= 3 && bytes[0] == 0xff {
        // AAC ADTS: a 12-bit sync and layer bits `00`.
        if (bytes[1] & 0xf6) == 0xf0 {
            return Some("audio/aac");
        }
        // MPEG audio Layer II or III frame: an 11-bit sync, a defined version and a valid bitrate and sample rate.
        // Layer I is left out because its header matches a UTF-16LE byte order mark.
        let layer = (bytes[1] >> 1) & 0x03;
        if (bytes[1] & 0xe0) == 0xe0
            && ((bytes[1] >> 3) & 0x03) != 1
            && (layer == 1 || layer == 2)
            && bytes[2] >> 4 != 0x0f
            && ((bytes[2] >> 2) & 0x03) != 0x03
        {
            return Some("audio/mpeg");
        }
    }
    // An Ogg page; a Theora identification header in the first packet marks video.
    if starts(&[0x4f, 0x67, 0x67, 0x53, 0x00]) {
        return Some(if bytes.get(28..35) == Some(b"\x80theora".as_slice()) { "video/ogg" } else { "audio/ogg" });
    }
    if starts(&[0x66, 0x4c, 0x61, 0x43]) {
        return Some("audio/flac");
    }
    None
}

/// `EXTENSIONS` (`ai/src/utils/media-type.ts`): the media type a path's extension names, for files whose bytes
/// don't sniff (`fileMediaType`'s fallback).
pub fn extension_media_type(path: &str) -> Option<&'static str> {
    let ext = path[path.rfind('.').map(|i| i + 1).unwrap_or(0)..].to_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "heic" => "image/heic",
        "heif" => "image/heif",
        "pdf" => "application/pdf",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "aif" | "aiff" => "audio/aiff",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        _ => return None,
    })
}

/// `mediaTypeExtension`: the file extension a media type is uploaded under (aliases first, then the first extension
/// of `EXTENSIONS` naming the type); `None` for a type no extension names.
pub fn media_type_extension(media_type: &str) -> Option<&'static str> {
    let kind = media_type.split(';').next().unwrap_or_default().trim().to_lowercase();
    let alias = match kind.as_str() {
        "audio/mp3" => Some("mp3"),
        "audio/m4a" | "audio/x-m4a" => Some("m4a"),
        "audio/webm" => Some("webm"),
        "audio/wave" | "audio/x-wav" => Some("wav"),
        "audio/x-flac" => Some("flac"),
        _ => None,
    };
    if alias.is_some() {
        return alias;
    }
    const ORDER: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "avif", "heic", "heif", "pdf", "mp4", "mov", "webm", "mkv", "avi", "mp3",
        "m4a", "wav", "ogg", "flac", "aac", "aif", "aiff", "txt", "md", "csv",
    ];
    ORDER.iter().copied().find(|ext| extension_media_type(&format!("x.{ext}")) == Some(kind.as_str()))
}

/// `fileMediaType`: sniffed magic bytes, then the path's extension.
pub fn file_media_type(bytes: &[u8], path: &str) -> Option<&'static str> {
    detect_media_type(bytes).or_else(|| extension_media_type(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_type_extensions() {
        assert_eq!(media_type_extension("audio/mpeg"), Some("mp3"));
        assert_eq!(media_type_extension("audio/x-wav; codecs=1"), Some("wav"));
        assert_eq!(media_type_extension("audio/webm"), Some("webm"));
        assert_eq!(media_type_extension("image/jpeg"), Some("jpg"));
        assert_eq!(media_type_extension("audio/pcm"), None);
    }

    fn hex(source: &str) -> Vec<u8> {
        (0..source.len()).step_by(2).map(|i| u8::from_str_radix(&source[i..i + 2], 16).unwrap()).collect()
    }

    fn latin1(text: &str) -> Vec<u8> {
        text.chars().map(|c| c as u32 as u8).collect()
    }

    /// media.test.ts (2.4.6, #68384): audio and video containers.
    #[test]
    fn detects_audio_and_video_containers() {
        assert_eq!(detect_media_type(b"RIFF\0\0\0\0WAVEfmt "), Some("audio/wav"));
        assert_eq!(detect_media_type(b"OggS\0\x02"), Some("audio/ogg"));
        assert_eq!(detect_media_type(b"fLaC\0\0\0\x22"), Some("audio/flac"));
        assert_eq!(detect_media_type(b"FORM\0\0\0\0AIFFCOMM"), Some("audio/aiff"));
        assert_eq!(detect_media_type(b"FORM\0\0\0\0AIFCCOMM"), Some("audio/aiff"));
        assert_eq!(detect_media_type(b"RIFF\0\0\0\0AVI LIST"), Some("video/x-msvideo"));
        assert_eq!(detect_media_type(&hex("1a45dfa39f4286810142f7810142f2810442f381084282847765626d")), Some("video/webm"));
        assert_eq!(detect_media_type(&hex("1a45dfa3a34286810142f7810142f2810442f381084282886d6174726f736b61")), Some("video/x-matroska"));
        assert_eq!(detect_media_type(&latin1(&format!("OggS\0\x02{}\x01\x2a\u{80}theora", "\0".repeat(20)))), Some("video/ogg"));
        assert_eq!(detect_media_type(&[0xff, 0xfe, 0x61, 0x00]), None);
        // ID3 only for major versions 2 to 4.
        assert_eq!(detect_media_type(&[0x49, 0x44, 0x33, 4, 0, 0]), Some("audio/mpeg"));
        assert_eq!(detect_media_type(&[0x49, 0x44, 0x33, 1, 2, 3]), None);
        assert_eq!(detect_media_type(b"ID3"), None);
        assert_eq!(detect_media_type(&[0xff, 0xfb, 0x90, 0x64]), Some("audio/mpeg"));
        assert_eq!(detect_media_type(&[0xff, 0xf1, 0x50, 0x80]), Some("audio/aac"));
        // A bad bitrate or sample rate, a reserved version or Layer I is not MPEG audio.
        assert_eq!(detect_media_type(&[0xff, 0xfb, 0xf0, 0x64]), None);
        assert_eq!(detect_media_type(&[0xff, 0xfb, 0x9c, 0x64]), None);
        assert_eq!(detect_media_type(&[0xff, 0xeb, 0x90, 0x64]), None);
        assert_eq!(detect_media_type(&[0xff, 0xff, 0x90, 0x64]), None);
        assert_eq!(detect_media_type(&[0xff, 0xfb]), None);
        assert_eq!(detect_media_type(b"OggS"), None);
    }

    #[test]
    fn extensions() {
        for (path, mime) in [("a.mkv", "video/x-matroska"), ("A.AVI", "video/x-msvideo"), ("x/y.aif", "audio/aiff"), ("z.aiff", "audio/aiff"), ("clip.mp3", "audio/mpeg")] {
            assert_eq!(extension_media_type(path), Some(mime), "{path}");
        }
        assert_eq!(extension_media_type("a.xyz"), None);
        assert_eq!(file_media_type(b"\x00\x01", "a.wav"), Some("audio/wav"));
        assert_eq!(file_media_type(b"fLaC\0\0\0\x22", "a.wav"), Some("audio/flac"));
    }
}
