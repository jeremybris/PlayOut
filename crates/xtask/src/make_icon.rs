//! `cargo xtask make-icon` (the port of scripts/make-icon.mjs).
//!
//! Generates PlayOut's application icon from the inline SVG logo below (an original design: the play triangle as
//! a faceted lime gem on a deep indigo rounded tile).
//!
//!   crates/xtask/assets/build/icon.png   1024x1024   the installer's source icon
//!   crates/xtask/assets/build/icon.ico   16, 32, 48, 64, 128, 256 (PNG-compressed entries; Windows exe +
//!                                        shortcut icon, written into PlayOut.exe by `cargo xtask dist`)
//!   resources/icon.png                   512x512     app icon at runtime (window / taskbar / about screen)
//!
//! The command verifies every file it wrote (PNG IHDR dimensions, ICO directory) and fails on any mismatch, so
//! it can run in CI.
//!
//! PORT-NOTE: the original rasterised the SVG in an offscreen Electron window (Chromium); here resvg does it.
//! The pictures are the same drawing but not the same bytes (another rasteriser, another PNG encoder), so
//! running the command changes the committed files; it is for a changed logo, not a check.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};

/// The sizes of the .ico file's pictures.
pub const ICO_SIZES: [u32; 6] = [16, 32, 48, 64, 128, 256];

/// A PNG file this command writes, with its size in pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub file: PathBuf,
    pub size: u32,
}

/// The PNG files of the workspace at `root`.
///
/// PORT-NOTE: `build/` is crates/xtask/assets/build (the installer's inputs are tooling files here).
pub fn outputs(root: &Path) -> Vec<Output> {
    vec![
        Output {
            file: crate::assets_dir(root).join("build").join("icon.png"),
            size: 1024,
        },
        Output {
            file: root.join("resources").join("icon.png"),
            size: 512,
        },
    ]
}

/// The .ico file of the workspace at `root`.
pub fn ico_file(root: &Path) -> PathBuf {
    crate::assets_dir(root).join("build").join("icon.ico")
}

// ---------------------------------------------------------------------------
// Logo
// ---------------------------------------------------------------------------

/// The PlayOut logo at a given pixel size (viewBox 1024 units): the play triangle as a faceted lime gem (light
/// upper, mid left and deep lower facets, a darker thickness under its lower edge) on a deep indigo tile. Each
/// facet is rounded with a round-joined stroke of its own colour, which keeps the shape crisp at 16 px.
pub fn logo_svg(size: u32) -> String {
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 1024 1024">
  <defs>
    <linearGradient id="tile" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#352a78"/>
      <stop offset="1" stop-color="#1c1548"/>
    </linearGradient>
    <radialGradient id="sheen" cx="0.28" cy="0.1" r="0.95">
      <stop offset="0" stop-color="#ffffff" stop-opacity="0.12"/>
      <stop offset="0.6" stop-color="#ffffff" stop-opacity="0"/>
    </radialGradient>
    <filter id="glow" x="-60%" y="-60%" width="220%" height="220%">
      <feGaussianBlur stdDeviation="56"/>
    </filter>
    <clipPath id="clip">
      <rect width="1024" height="1024" rx="224"/>
    </clipPath>
  </defs>
  <g clip-path="url(#clip)">
    <rect width="1024" height="1024" fill="url(#tile)"/>
    <rect width="1024" height="1024" fill="url(#sheen)"/>
    <rect x="16" y="16" width="992" height="992" rx="208" fill="none" stroke="#ffffff" stroke-opacity="0.08" stroke-width="32"/>
    <polygon points="372,228 372,736 776,482" fill="#8cff2a" opacity="0.35" filter="url(#glow)"/>
    <g stroke-linejoin="round" stroke-width="36">
      <polygon points="372,736 776,482 776,560 372,814" fill="#1f9b2c" stroke="#1f9b2c"/>
      <polygon points="372,228 776,482 500,488" fill="#d9ff5c" stroke="#d9ff5c"/>
      <polygon points="372,228 500,488 372,736" fill="#a6ec1e" stroke="#a6ec1e"/>
      <polygon points="372,736 500,488 776,482" fill="#3fd23a" stroke="#3fd23a"/>
    </g>
    <g stroke="#ffffff" stroke-opacity="0.35" stroke-width="6" fill="none" stroke-linecap="round">
      <line x1="372" y1="228" x2="500" y2="488"/>
      <line x1="500" y1="488" x2="776" y2="482"/>
      <line x1="500" y1="488" x2="372" y2="736"/>
    </g>
  </g>
</svg>"##
    )
}

// ---------------------------------------------------------------------------
// PNG / ICO helpers
// ---------------------------------------------------------------------------

const PNG_SIGNATURE: [u8; 8] = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

fn u16_le(buf: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(at..at + 2)?.try_into().ok()?))
}

fn u32_le(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn u32_be(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

/// Width and height from a PNG's IHDR chunk (the first chunk after the 8-byte signature).
pub fn png_size(buf: &[u8]) -> Result<(u32, u32)> {
    if buf.len() < 24 || buf[..8] != PNG_SIGNATURE || &buf[12..16] != b"IHDR" {
        bail!("not a PNG file");
    }
    match (u32_be(buf, 16), u32_be(buf, 20)) {
        (Some(width), Some(height)) => Ok((width, height)),
        _ => bail!("not a PNG file"),
    }
}

/// ICO container with PNG-compressed images (supported since Windows Vista), from `(size, png bytes)` pairs.
/// Layout: ICONDIR (6 bytes) + ICONDIRENTRY[count] (16 bytes each) + image data.
pub fn encode_ico(images: &[(u32, Vec<u8>)]) -> Result<Vec<u8>> {
    const HEADER: usize = 6;
    const ENTRY: usize = 16;
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // 1 = icon (2 would be cursor)
    out.extend_from_slice(&(images.len() as u16).to_le_bytes());
    let mut offset = HEADER + ENTRY * images.len();
    for (size, png) in images {
        if *size > 256 {
            bail!("ICO entries are limited to 256 px (got {size})");
        }
        let side = if *size == 256 { 0 } else { *size as u8 }; // 0 means 256
        out.push(side); // width
        out.push(side); // height
        out.push(0); // palette size (none)
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // colour planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(png.len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += png.len();
    }
    for (_, png) in images {
        out.extend_from_slice(png);
    }
    Ok(out)
}

/// A directory entry of an ICO file with the embedded image bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcoEntry {
    pub width: u32,
    pub height: u32,
    pub bits_per_pixel: u16,
    pub data: Vec<u8>,
}

/// Directory entries of an ICO file with the embedded image bytes (for verification).
pub fn decode_ico(buf: &[u8]) -> Result<Vec<IcoEntry>> {
    if buf.len() < 6 || u16_le(buf, 0) != Some(0) || u16_le(buf, 2) != Some(1) {
        bail!("not an ICO file");
    }
    let count = u16_le(buf, 4).unwrap_or(0) as usize;
    let mut entries = Vec::with_capacity(count);
    for i in 0..count {
        let o = 6 + i * 16;
        // PORT-NOTE: a directory that points outside the file is an error (the original read what was there).
        let truncated = || anyhow!("not an ICO file (entry {i} is outside the file)");
        let length = u32_le(buf, o + 8).ok_or_else(truncated)? as usize;
        let offset = u32_le(buf, o + 12).ok_or_else(truncated)? as usize;
        let data = buf
            .get(offset..offset.saturating_add(length))
            .ok_or_else(truncated)?;
        entries.push(IcoEntry {
            width: if buf[o] == 0 { 256 } else { u32::from(buf[o]) },
            height: if buf[o + 1] == 0 {
                256
            } else {
                u32::from(buf[o + 1])
            },
            bits_per_pixel: u16_le(buf, o + 6).ok_or_else(truncated)?,
            data: data.to_vec(),
        });
    }
    Ok(entries)
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Rasterise the logo at `size` px; returns PNG bytes with alpha.
pub fn render_png(size: u32) -> Result<Vec<u8>> {
    use resvg::{tiny_skia, usvg};
    let tree = usvg::Tree::from_str(
        &logo_svg(size),
        &usvg::Options::default(),
        &usvg::Resolvers::default(),
    )
    .map_err(|e| anyhow!("the logo SVG cannot be read: {e}"))?;
    let mut pixmap = tiny_skia::Pixmap::new(size, size)
        .ok_or_else(|| anyhow!("cannot make a {size} px picture"))?;
    // The SVG's own width and height are `size`, its viewBox 1024: usvg scales the drawing itself.
    resvg::render(
        &tree,
        tiny_skia::Transform::identity(),
        &mut pixmap.as_mut(),
    );
    // As the original checked its capture: the centre of the tile is never transparent.
    let centre = pixmap
        .pixel(size / 2, size / 2)
        .map(|p| p.alpha())
        .unwrap_or(0);
    if centre == 0 {
        bail!("the render of the {size} px icon is blank");
    }
    pixmap
        .encode_png()
        .map_err(|e| anyhow!("cannot encode the {size} px icon: {e}"))
}

fn relative(root: &Path, file: &Path) -> String {
    file.strip_prefix(root)
        .unwrap_or(file)
        .to_string_lossy()
        .replace('\\', "/")
}

/// `n.toLocaleString()` of the original's log lines (en-US digit grouping).
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn write_out(root: &Path, file: &Path, data: &[u8]) -> Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, data).with_context(|| format!("cannot write {}", file.display()))?;
    println!(
        "  wrote {} ({} bytes)",
        relative(root, file),
        grouped(data.len())
    );
    Ok(())
}

/// Re-read every output and check its dimensions; returns the lines of the report and the number of problems.
pub fn verify(root: &Path) -> Result<(Vec<String>, usize)> {
    let mut lines = Vec::new();
    let mut problems = 0;
    let mut check = |ok: bool, message: String| {
        lines.push(format!("  {} {message}", if ok { "ok  " } else { "FAIL" }));
        if !ok {
            problems += 1;
        }
    };
    for Output { file, size } in outputs(root) {
        let bytes =
            std::fs::read(&file).with_context(|| format!("cannot read {}", file.display()))?;
        let (width, height) = png_size(&bytes).with_context(|| file.display().to_string())?;
        check(
            width == size && height == size,
            format!(
                "{} is {width}x{height} (expected {size})",
                relative(root, &file)
            ),
        );
    }
    let ico = ico_file(root);
    let entries = decode_ico(
        &std::fs::read(&ico).with_context(|| format!("cannot read {}", ico.display()))?,
    )?;
    check(
        entries.len() == ICO_SIZES.len(),
        format!(
            "{} has {} entries (expected {})",
            relative(root, &ico),
            entries.len(),
            ICO_SIZES.len()
        ),
    );
    for (i, entry) in entries.iter().enumerate() {
        // PORT-NOTE: an entry beyond the expected six is a failure line (the original printed "expected
        // undefined" for it).
        let expected = ICO_SIZES.get(i).copied().unwrap_or(0);
        let (width, height) = png_size(&entry.data).with_context(|| format!("ico entry {i}"))?;
        check(
            entry.width == expected && entry.height == expected && width == expected && height == expected,
            format!(
                "ico entry {i}: directory {}x{}, PNG {width}x{height}, {} bpp (expected {expected})",
                entry.width, entry.height, entry.bits_per_pixel
            ),
        );
    }
    Ok((lines, problems))
}

/// The command: render and write the three files, then verify them; with `--verify` only verify.
pub fn run(root: &Path, args: &[String]) -> Result<bool> {
    // PORT-NOTE: `--verify` is new: the committed files can be checked without being redrawn.
    if !args.iter().any(|a| a == "--verify") {
        println!("Rendering PlayOut icon");
        let mut sizes: Vec<u32> = ICO_SIZES
            .iter()
            .copied()
            .chain(outputs(root).iter().map(|o| o.size))
            .collect();
        sizes.sort_unstable();
        sizes.dedup();
        let mut pngs = std::collections::BTreeMap::new();
        for size in sizes {
            pngs.insert(size, render_png(size)?);
            println!("  rendered {size} px");
        }
        let png = |size: u32| {
            pngs.get(&size)
                .cloned()
                .ok_or_else(|| anyhow!("no {size} px render"))
        };
        for Output { file, size } in outputs(root) {
            write_out(root, &file, &png(size)?)?;
        }
        let images = ICO_SIZES
            .iter()
            .map(|size| Ok((*size, png(*size)?)))
            .collect::<Result<Vec<_>>>()?;
        write_out(root, &ico_file(root), &encode_ico(&images)?)?;
    }
    println!("Verifying");
    let (lines, problems) = verify(root)?;
    for line in lines {
        println!("{line}");
    }
    if problems > 0 {
        bail!("{problems} icon file(s) failed verification");
    }
    println!("Done");
    Ok(true)
}

#[cfg(test)]
mod tests {
    // Not in the original (make-icon.mjs had no test file; it verified its own output when run).
    use super::*;

    #[test]
    fn png_size_reads_the_ihdr_chunk() {
        let png = render_png(16).unwrap();
        assert_eq!(png_size(&png).unwrap(), (16, 16));
        assert!(png_size(b"GIF89a").is_err());
        assert!(png_size(&[0u8; 40]).is_err());
    }

    #[test]
    fn ico_round_trips_and_writes_256_as_0() {
        let ico = encode_ico(&[(16, vec![1, 2, 3]), (256, vec![4, 5])]).unwrap();
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 2, 0]);
        assert_eq!((ico[6], ico[7]), (16, 16));
        assert_eq!((ico[22], ico[23]), (0, 0));
        let entries = decode_ico(&ico).unwrap();
        assert_eq!(
            entries,
            vec![
                IcoEntry {
                    width: 16,
                    height: 16,
                    bits_per_pixel: 32,
                    data: vec![1, 2, 3]
                },
                IcoEntry {
                    width: 256,
                    height: 256,
                    bits_per_pixel: 32,
                    data: vec![4, 5]
                },
            ]
        );
        assert!(encode_ico(&[(512, vec![])]).is_err());
        assert!(decode_ico(b"nope").is_err());
        // A directory that points past the end of the file.
        assert!(decode_ico(&ico[..ico.len() - 1]).is_err());
    }

    #[test]
    fn renders_the_logo_with_a_transparent_corner_and_an_opaque_centre() {
        let svg = logo_svg(64);
        assert!(svg.starts_with("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"64\" height=\"64\" viewBox=\"0 0 1024 1024\">"));
        assert!(svg.ends_with("</svg>"));
        let tree = resvg::usvg::Tree::from_str(
            &svg,
            &resvg::usvg::Options::default(),
            &resvg::usvg::Resolvers::default(),
        )
        .unwrap();
        let mut pixmap = resvg::tiny_skia::Pixmap::new(64, 64).unwrap();
        resvg::render(
            &tree,
            resvg::tiny_skia::Transform::identity(),
            &mut pixmap.as_mut(),
        );
        // The tile is rounded: its corner is transparent, its middle the lime gem (more green than blue).
        assert_eq!(pixmap.pixel(0, 0).unwrap().alpha(), 0);
        let centre = pixmap.pixel(34, 32).unwrap();
        assert_eq!(centre.alpha(), 255);
        assert!(
            centre.green() > centre.blue() && centre.green() > 150,
            "{centre:?}"
        );
        // The top edge of the tile is the indigo gradient.
        let tile = pixmap.pixel(32, 4).unwrap();
        assert!(tile.blue() > tile.green(), "{tile:?}");
    }

    #[test]
    fn the_committed_icon_files_pass_verification() {
        let (lines, problems) = verify(&crate::workspace_root()).unwrap();
        assert_eq!(problems, 0, "{lines:#?}");
        assert_eq!(lines.len(), 2 + 1 + ICO_SIZES.len());
    }

    #[test]
    fn groups_digits_as_the_original_log_did() {
        assert_eq!(grouped(0), "0");
        assert_eq!(grouped(999), "999");
        assert_eq!(grouped(1000), "1,000");
        assert_eq!(grouped(1234567), "1,234,567");
    }
}
