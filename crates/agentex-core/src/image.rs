//! Images for vision models: attached to a prompt, or returned by the read
//! tool. They are kept as base64 PNG/JPEG/GIF/WebP, scaled down when too big
//! for the APIs, like ZCode does.

use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};

/// Largest image sent: base64 of this stays under the Anthropic API's 5 MB.
pub const MAX_BYTES: usize = 3_750_000;
/// Largest side sent as is; the APIs downscale bigger images anyway.
const MAX_DIMENSION: u32 = 2000;
/// The longest side a scaled-down image gets.
const TARGET_DIMENSION: u32 = 1568;
/// Files bigger than this are not read at all.
const MAX_INPUT_BYTES: u64 = 20 * 1024 * 1024;

/// Sent instead of an image, or as the read tool's error, when the provider's
/// model takes no images.
pub const UNSUPPORTED: &str = "The current model does not support image input";

/// An image as the Anthropic Messages API takes it, which is also how it is
/// saved in sessions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ImageSource {
    Base64 { media_type: String, data: String },
}

impl ImageSource {
    pub fn media_type(&self) -> &str {
        match self {
            Self::Base64 { media_type, .. } => media_type,
        }
    }

    pub fn base64(&self) -> &str {
        match self {
            Self::Base64 { data, .. } => data,
        }
    }

    /// `data:<type>;base64,<data>`, as OpenAI-compatible APIs take images.
    pub fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.media_type(), self.base64())
    }

    pub fn bytes(&self) -> Result<Vec<u8>> {
        Ok(STANDARD.decode(self.base64())?)
    }

    /// The decoded size for people, like `312 B` or `48 KB`.
    pub fn size_label(&self) -> String {
        let n = self.base64().len() / 4 * 3;
        match n {
            0..1024 => format!("{n} B"),
            1024..1_048_576 => format!("{} KB", n / 1024),
            _ => format!("{:.1} MB", n as f64 / 1_048_576.0),
        }
    }
}

/// The image type of `bytes`, among those the APIs take.
pub fn sniff(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', ..] => Some("image/gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("image/webp"),
        _ => None,
    }
}

/// Whether `path` names an image the read tool returns as one (by extension).
pub fn is_image_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "png" | "jpg" | "jpeg" | "gif" | "webp"
        )
    })
}

/// Reads an image file; see [`from_bytes`].
pub fn load(path: &Path) -> Result<ImageSource> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("reading {}", path.display()))?
        .len();
    if size > MAX_INPUT_BYTES {
        bail!(
            "{} is too large ({} MB; images up to {} MB)",
            path.display(),
            size / 1024 / 1024,
            MAX_INPUT_BYTES / 1024 / 1024
        );
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    from_bytes(bytes).with_context(|| format!("reading image {}", path.display()))
}

/// An image ready to send. PNG, JPEG, GIF and WebP pass through when small
/// enough; anything else the decoder knows (TIFF, BMP, as clipboards hold)
/// becomes PNG; a too-big image is scaled down.
pub fn from_bytes(bytes: Vec<u8>) -> Result<ImageSource> {
    let media_type = sniff(&bytes);
    let (width, height) = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()?
        .into_dimensions()
        .map_err(|e| anyhow!("not a supported image: {e}"))?;
    let fits = bytes.len() <= MAX_BYTES && width.max(height) <= MAX_DIMENSION;
    if let (Some(media_type), true) = (media_type, fits) {
        return Ok(encode(media_type, &bytes));
    }
    let img = image::load_from_memory(&bytes).map_err(|e| anyhow!("cannot decode image: {e}"))?;
    let img = if width.max(height) > MAX_DIMENSION {
        img.resize(
            TARGET_DIMENSION,
            TARGET_DIMENSION,
            image::imageops::FilterType::Triangle,
        )
    } else {
        img
    };
    let mut png = Vec::new();
    img.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)?;
    if png.len() <= MAX_BYTES {
        return Ok(encode("image/png", &png));
    }
    // Photos compress far better as JPEG.
    let mut jpeg = Vec::new();
    image::DynamicImage::ImageRgb8(img.to_rgb8()).write_with_encoder(
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85),
    )?;
    if jpeg.len() <= MAX_BYTES {
        return Ok(encode("image/jpeg", &jpeg));
    }
    bail!("image is too large even after scaling it down")
}

fn encode(media_type: &str, bytes: &[u8]) -> ImageSource {
    ImageSource::Base64 {
        media_type: media_type.into(),
        data: STANDARD.encode(bytes),
    }
}

/// Image paths mentioned in a prompt as `@path` or `@"path with spaces"`,
/// resolved against `cwd`. Only paths with an image extension count, so
/// `@user` or `@src/main.rs` stay plain text.
pub fn mentions(prompt: &str, cwd: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(off) = prompt[from..].find('@') {
        let at = from + off;
        from = at + 1;
        // Only at the start of a word, so emails don't count.
        if prompt[..at]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace())
        {
            continue;
        }
        let rest = &prompt[at + 1..];
        let token = if let Some(quoted) = rest.strip_prefix('"') {
            let Some(end) = quoted.find('"') else {
                continue;
            };
            &quoted[..end]
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            rest[..end].trim_end_matches([',', ';', ')', '?', '!'])
        };
        let token = token.strip_suffix('.').unwrap_or(token);
        let expanded = match token.strip_prefix("~/") {
            Some(t) => dirs::home_dir().map_or_else(|| PathBuf::from(token), |h| h.join(t)),
            None => PathBuf::from(token),
        };
        if !token.is_empty() && is_image_path(&expanded) {
            out.push(crate::tools::resolve(cwd, &expanded.to_string_lossy()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbImage::from_fn(w, h, |x, y| image::Rgb([x as u8, y as u8, 7]));
        let mut out = Vec::new();
        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn small_images_pass_through() {
        let bytes = png(4, 3);
        let img = from_bytes(bytes.clone()).unwrap();
        assert_eq!(img.media_type(), "image/png");
        assert_eq!(img.bytes().unwrap(), bytes);
        assert!(img.data_url().starts_with("data:image/png;base64,iVBOR"));
    }

    #[test]
    fn big_images_are_scaled_down() {
        let img = from_bytes(png(3000, 1500)).unwrap();
        let out = image::load_from_memory(&img.bytes().unwrap()).unwrap();
        assert_eq!((out.width(), out.height()), (1568, 784));
    }

    #[test]
    fn other_formats_become_png() {
        let img = image::RgbImage::new(2, 2);
        let mut bmp = Vec::new();
        img.write_to(&mut Cursor::new(&mut bmp), image::ImageFormat::Bmp)
            .unwrap();
        assert_eq!(from_bytes(bmp).unwrap().media_type(), "image/png");
        assert!(from_bytes(b"not an image".to_vec()).is_err());
    }

    #[test]
    fn serde_shape_matches_anthropic() {
        let img = encode("image/png", b"x");
        assert_eq!(
            serde_json::to_value(&img).unwrap(),
            serde_json::json!({"type": "base64", "media_type": "image/png", "data": "eA=="})
        );
    }

    #[test]
    fn finds_image_mentions() {
        let cwd = Path::new("/w");
        assert_eq!(
            mentions(
                "@a.png look at @shots/b.JPG, and @\"my shot.webp\" not a@b.png nor @src/main.rs.",
                cwd
            ),
            [
                PathBuf::from("/w/a.png"),
                PathBuf::from("/w/shots/b.JPG"),
                PathBuf::from("/w/my shot.webp"),
            ]
        );
        assert_eq!(
            mentions("see @/tmp/x.gif.", cwd),
            [PathBuf::from("/tmp/x.gif")]
        );
        assert!(mentions("mail me@x.png @user", cwd).is_empty());
    }
}
