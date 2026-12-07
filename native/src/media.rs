//! Image decoding shared by the downloader, desktop reader, PDF exporter and
//! headless web API.
//!
//! The `image` crate covers the common web formats. JPEG XL is different: it is
//! not supported by `image` at all, yet the Kagane connector requests it by
//! default. `jxl-oxide` registers a decoder hook with `image`, and pages stored
//! as `.jxl` are transcoded to WebP so that every consumer (this application,
//! other CBZ readers, and the browser) can display them.

use image::{DynamicImage, ExtendedColorType, ImageReader};
use std::io::Cursor;
use std::sync::Once;

/// Extensions this build can decode to pixels.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub const DECODABLE_EXTENSIONS: &[&str] =
    &["jpg", "jpeg", "png", "webp", "gif", "bmp", "tiff", "jxl"];

/// Extensions always treated as chapter pages, including formats that are
/// stored as-is but cannot be decoded by this build (AVIF is served to browsers
/// unchanged, and has no pure-Rust decoder here).
pub const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "bmp", "tiff", "avif", "jxl",
];

/// Extensions that are valid pages but must be transcoded before display.
const TRANSCODED_EXTENSIONS: &[&str] = &["jxl"];

/// Upper bound for a single decoded page, matching the cover-image guard.
const MAX_PAGE_PIXELS: u64 = 40_000_000;

/// Extension used when a page has to be transcoded.
pub const TRANSCODED_EXTENSION: &str = "webp";

/// MIME type advertised for transcoded pages.
pub const TRANSCODED_MIME: &str = "image/webp";

/// Register decoders that `image` does not provide. Safe to call repeatedly.
pub fn install_image_decoders() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // `register_image_decoding_hook` is idempotent and returns `false` when
        // the hook was already installed, so a failed registration here just
        // means another call site won the race.
        jxl_oxide::integration::register_image_decoding_hook();
    });
}

/// Whether `extension` names a format this build can decode.
#[cfg_attr(not(feature = "gui"), allow(dead_code))]
pub fn is_decodable(extension: &str) -> bool {
    DECODABLE_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(extension))
}

/// Whether `extension` names a chapter page format.
pub fn is_image_extension(extension: &str) -> bool {
    IMAGE_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(extension))
}

/// Whether pages with this extension must be transcoded before display.
pub fn needs_transcode(extension: &str) -> bool {
    TRANSCODED_EXTENSIONS
        .iter()
        .any(|known| known.eq_ignore_ascii_case(extension))
}

/// Whether a page path needs transcoding before it can be displayed.
pub fn page_needs_transcode(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(needs_transcode)
}

/// Decode image bytes in any supported format, including JPEG XL.
pub fn decode_image_bytes(bytes: &[u8]) -> Result<DynamicImage, String> {
    install_image_decoders();
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| format!("could not read image header: {error}"))?
        .decode()
        .map_err(|error| format!("could not decode image: {error}"))
}

/// Transcode a page to a format every consumer can display.
///
/// Returns the encoded bytes together with the extension to store them under.
/// Encoding is lossless WebP, which keeps the decoded pixels intact while
/// staying smaller than PNG for most scanned artwork.
pub fn transcode_page(bytes: &[u8]) -> Result<(Vec<u8>, &'static str), String> {
    let image = decode_image_bytes(bytes)?;
    let (width, height) = (image.width(), image.height());
    if width == 0 || height == 0 {
        return Err("decoded page has no pixels".to_owned());
    }
    if u64::from(width) * u64::from(height) > MAX_PAGE_PIXELS {
        return Err(format!(
            "decoded page is {width}x{height}, above the {MAX_PAGE_PIXELS} pixel limit"
        ));
    }
    use image::{codecs::webp::WebPEncoder, ImageEncoder};
    let rgba = image.to_rgba8();
    let mut encoded = Vec::new();
    WebPEncoder::new_lossless(&mut encoded)
        .write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            ExtendedColorType::Rgba8,
        )
        .map_err(|error| format!("could not encode WebP page: {error}"))?;
    Ok((encoded, TRANSCODED_EXTENSION))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Smallest possible PNG built in memory so the test needs no fixture.
    fn sample_png() -> Vec<u8> {
        let mut png = Vec::new();
        let image = image::RgbaImage::from_pixel(2, 2, image::Rgba([10, 20, 30, 255]));
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode fixture png");
        png
    }

    #[test]
    fn decodes_png_and_known_extensions() {
        let png = sample_png();
        let decoded = decode_image_bytes(&png).expect("decode png");
        assert_eq!((decoded.width(), decoded.height()), (2, 2));
        assert!(is_decodable("PNG"));
        assert!(is_decodable("jxl"));
        assert!(is_decodable("tiff"));
        assert!(!is_decodable("exe"));
    }

    #[test]
    fn transcode_produces_lossless_webp() {
        let (bytes, extension) = transcode_page(&sample_png()).expect("transcode png");
        assert_eq!(extension, "webp");
        assert!(bytes.starts_with(b"RIFF"));
        assert_eq!(&bytes[8..12], b"WEBP");
        let decoded = decode_image_bytes(&bytes).expect("decode transcoded webp");
        assert_eq!((decoded.width(), decoded.height()), (2, 2));
        // Lossless round-trip keeps the exact source pixels.
        assert_eq!(
            decoded.to_rgba8().as_raw(),
            &[10, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255, 10, 20, 30, 255]
        );
    }

    #[test]
    fn transcode_rejects_non_image_bytes() {
        let error = transcode_page(b"not an image at all").unwrap_err();
        assert!(!error.is_empty());
    }

    #[test]
    fn jpeg_xl_decoder_hook_is_installed() {
        install_image_decoders();
        // `false` here means the hook for JPEG XL is already registered, which is
        // exactly what the second call must report.
        assert!(!jxl_oxide::integration::register_image_decoding_hook());
    }

    #[test]
    fn transcode_helpers_are_extension_driven() {
        assert!(needs_transcode("jxl"));
        assert!(needs_transcode("JXL"));
        assert!(!needs_transcode("png"));
        assert!(page_needs_transcode(std::path::Path::new("001.jxl")));
        assert!(!page_needs_transcode(std::path::Path::new("001.webp")));
        assert!(!page_needs_transcode(std::path::Path::new("001")));
    }
}
