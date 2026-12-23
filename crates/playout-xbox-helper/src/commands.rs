//! The helper's commands. Each one writes its output under a ".playout-partial" name, verifies it, and only
//! then gives it its final name; the done line is written after that.

use std::fs::{self, File};
#[cfg(test)]
use std::io::Read;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::Engine;

use crate::chd_io;
use crate::error::{library_detail, CancelToken, HelperError, Result};
use crate::image_tree::{self, Extracted};
use crate::output::{self, JsonObject};
use crate::xiso::reader::{self, VolumeInfo, Xiso};
use crate::xiso::source::{self, ImageFormat};
use crate::xiso::title::{self, TitleKind};
use crate::xiso::zar::{self, ZarReader};
use crate::xiso::{cci, ciso, validate, writer, xgd, Image, OffsetStream, ProgressEvent, HEADER_OFFSET, SECTOR_SIZE};

pub const VERSION: &str = "1.3.0";

pub const USAGE: &str = r#"PlayOutXbox <command> <paths...> [--overwrite]
  trim    <in.iso> <out.iso>     Redump / plain Xbox or Xbox 360 image -> optimized XISO (video partition and
                                 padding removed), verified file-by-file against the source
  extract <image> <outDir>       ISO / CSO / CCI / CHD / ZAR -> folder (unsafe names sanitized), verified
  pack    <inDir> <out.iso>      game folder -> XISO, verified file-by-file against the folder
  zar     <in.iso|inDir> <out.zar>  ISO or folder -> ZArchive (Xenia), verified
  chd     <in.iso> <out.chd>     Xbox DVD -> CHD v5 (chdman createdvd preset), optimized XISO inside, verified
  toiso   <in.chd|in.zar|in.cso|in.cci> <out.iso>  back to a plain ISO, verified
  info    <image>                JSON: format, XGD generation, platform, optimized, title
  read    <in.chd> <offset> <length>  any CHD (CD, DVD, ...): up to 1 MiB of its image, base64 (1.3.0+)
stdout: one JSON object per line - {"type":"progress","phase":..,"percent":..} while working, then
{"type":"done",..} or {"type":"error","message":..} (with "refused":true when the input itself is
refused: not an Xbox image, damaged, wrong kind). stderr: free-form diagnostics.
Exit 0 = verified success (or skipped), 1 = failed, 2 = usage, 3 = cancelled.
Outputs are written as <name>.playout-partial<ext> (a folder: <outDir>.playout-partial) and renamed
into place only after verification; a killed run can leave those behind for the caller to delete."#;

const PARTIAL_MARKER: &str = ".playout-partial";

/// Where an image's XDVDFS game partition is, and what the image is.
pub struct Located {
    pub volume: VolumeInfo,
    pub skip_sectors: Option<u32>,
}

impl Located {
    /// The game partition is not at the start of the file: a full (Redump) disc dump with a video partition.
    pub fn is_redump(&self) -> bool {
        self.volume.disc_lseek != 0 || self.skip_sectors.is_some_and(|skip| skip > 0)
    }

    pub fn partition_offset(&self) -> u64 {
        match self.skip_sectors {
            Some(skip) => skip as u64 * SECTOR_SIZE,
            None => self.volume.disc_lseek,
        }
    }
}

pub fn unknown(command: &str) -> i32 {
    output::error(&format!("unknown command '{command}' (--help lists the commands)"), false);
    2
}

fn join_first(items: &[String], count: usize) -> String {
    items.iter().take(count).cloned().collect::<Vec<_>>().join("; ")
}

// ---------------------------------------------------------------- trim

pub fn trim(input: &str, output: &str, overwrite: bool, cancel: &CancelToken) -> Result<i32> {
    require_file(input)?;
    let kind = detect(input)?;
    if kind != "iso" {
        return Err(HelperError::user(format!("trim needs a plain .iso image, not {kind}")));
    }
    let located = locate(input)?;
    let identity = identify_path(input, &located)?;

    if !located.is_redump() && is_optimized_path(input)? {
        // Nothing to convert, but a damaged image is reported rather than passed as fine.
        let audit = audit_path(input, false)?;
        if !audit.is_valid {
            return Err(HelperError::user(format!("the image is damaged: {}", join_first(&audit.issues, 5))));
        }
        output::done(|w| {
            w.string("skipped", "already optimized");
            identity.write(w);
        });
        return Ok(0);
    }

    prepare_output(input, output, overwrite)?;
    let partial = partial_file(output);
    output::stages(2); // trim, verify
    let work = rewrite_verified(input, &located, &partial, "trim", cancel).and_then(|()| commit(&partial, output, overwrite));
    if let Err(error) = work {
        try_delete(&partial);
        return Err(error);
    }

    let (input_bytes, output_bytes) = (file_length(input)?, file_length(output)?);
    output::done(|w| {
        w.string("output", &full_path_text(output));
        w.unsigned("inputBytes", input_bytes);
        w.unsigned("outputBytes", output_bytes);
        w.boolean("redump", located.is_redump());
        identity.write(w);
    });
    Ok(0)
}

/// Rewrites `input` into an optimized XISO at `target` (game partition only, extract-xiso optimized layout -
/// what XISO Studio's Convert does), then audits it and compares every file (path, size, SHA-256) with the
/// source. The source is only read.
fn rewrite_verified(input: &str, located: &Located, target: &Path, phase: &str, cancel: &CancelToken) -> Result<()> {
    try_delete(target);
    // progress stays at 0 until done when the total cannot be had; the conversion itself reports real problems
    let total = open_partition(input, located)
        .and_then(|mut image| image_tree::from_image(&mut image))
        .map(|files| image_tree::total_bytes(&files))
        .unwrap_or(0);

    output::progress(phase, 0.0);
    let before = fs::metadata(input).ok().map(|m| (m.len(), m.modified().ok()));
    {
        // The whole image, its partition found already (the original handed the library the path and the
        // partition's first sector).
        let offset = located.partition_offset();
        let volume = VolumeInfo { disc_lseek: offset, header_offset: offset + HEADER_OFFSET, ..located.volume.clone() };
        let mut image = Xiso::with_volume(source::open_image_stream(input)?, &file_name(Path::new(input)), volume);
        writer::rewrite(&mut image, input, target, cancel, &mut bytes_progress(phase, total))?;
    }
    let after = fs::metadata(input).ok().map(|m| (m.len(), m.modified().ok()));
    if before.is_none() || before != after {
        return Err(HelperError::user("the source image changed during the rewrite; stopping"));
    }
    if !target.is_file() {
        return Err(HelperError::user("XISOSharp produced no output"));
    }
    output::progress(phase, 100.0);
    verify_image_against_source(input, target, true, cancel)
}

fn verify_image_against_source(source: &str, output: &Path, require_optimized: bool, cancel: &CancelToken) -> Result<()> {
    output::phase("verify");
    let output_text = output.to_string_lossy().into_owned();
    let audit = audit_path(&output_text, require_optimized)?;
    if !audit.is_valid {
        return Err(HelperError::user(format!(
            "the output failed the integrity audit: {}",
            join_first(&audit.issues, 5)
        )));
    }
    let issues = validate::validate_conversion(source, &output_text, cancel)?;
    if !issues.is_empty() {
        let shown: Vec<String> = issues.iter().take(5).map(|i| format!("{} {}", i.kind, i.path)).collect();
        return Err(HelperError::user(format!("the output does not match the source: {}", shown.join("; "))));
    }
    output::progress("verify", 100.0);
    Ok(())
}

// ---------------------------------------------------------------- extract

pub fn extract(input: &str, out_dir: &str, _overwrite: bool, cancel: &CancelToken) -> Result<i32> {
    require_file(input)?;
    let kind = detect(input)?;
    let final_dir = full_path(out_dir);
    let final_text = final_dir.to_string_lossy().into_owned();
    if final_dir.is_file() {
        return Err(HelperError::user(format!("{final_text} is a file")));
    }
    if final_dir.is_dir() && !is_empty_dir(&final_dir)? {
        return Err(HelperError::user(format!("{final_text} already exists and is not empty")));
    }
    let partial = PathBuf::from(format!("{}{PARTIAL_MARKER}", final_text.trim_end_matches(['\\', '/'])));
    if partial.is_dir() {
        fs::remove_dir_all(&partial)?;
    }

    output::stages(2);
    let work = (|| -> Result<(usize, u64, usize)> {
        let (files, bytes, renamed);
        if kind == "zar" {
            let mut archive = ZarReader::open(Path::new(input))?;
            let (expected, changed) = image_tree::map_for_extract(&image_tree::entries_of_zar(&archive)?);
            renamed = changed;
            files = expected.len();
            bytes = expected.iter().map(|f| f.file.size).sum();
            output::progress("extract", 0.0);
            zar::extract(&mut archive, &partial, cancel, &mut bytes_progress("extract", bytes))?;
            verify_folder(&partial, &expected, &mut |path| archive.hash_file(path), cancel)?;
        } else {
            let mut image = open_image(input, kind)?;
            let (expected, changed) = image_tree::map_for_extract(&image_tree::entries_of_image(&mut image)?);
            renamed = changed;
            files = expected.len();
            bytes = expected.iter().map(|f| f.file.size).sum();
            output::progress("extract", 0.0);
            reader::unpack(&mut image, &partial, cancel, &mut bytes_progress("extract", bytes))?;
            verify_folder(&partial, &expected, &mut |path| image.hash_file(path), cancel)?;
        }

        // The folder was checked to be absent or empty before the work; anything there now is not ours.
        if final_dir.is_file() || (final_dir.is_dir() && !is_empty_dir(&final_dir)?) {
            return Err(HelperError::user(format!("{out_dir} appeared during the conversion")));
        }
        if final_dir.is_dir() {
            fs::remove_dir(&final_dir)?;
        }
        fs::rename(&partial, &final_dir)?;
        Ok((files, bytes, renamed))
    })();
    let (files, bytes, renamed) = match work {
        Ok(result) => result,
        Err(error) => {
            try_delete_dir(&partial);
            return Err(error);
        }
    };

    output::done(|w| {
        w.string("output", &final_text);
        w.unsigned("files", files as u64);
        w.unsigned("bytes", bytes);
        w.unsigned("renamed", renamed as u64);
    });
    Ok(0)
}

/// Checks an extracted folder against the source tree: the same number of files, and every source file at the
/// host path its (sanitized) name maps to, with the source's size and SHA-256. Nothing is left unchecked.
fn verify_folder(
    folder: &Path,
    expected: &[Extracted],
    source_hash: &mut dyn FnMut(&str) -> Result<Option<[u8; 32]>>,
    cancel: &CancelToken,
) -> Result<()> {
    output::phase("verify");
    let actual = image_tree::from_folder(folder)?;
    let expected_bytes: u64 = expected.iter().map(|f| f.file.size).sum();
    if actual.len() != expected.len() || image_tree::total_bytes(&actual) != expected_bytes {
        return Err(HelperError::user(format!(
            "extracted {} files / {} bytes, expected {} / {expected_bytes}",
            actual.len(),
            image_tree::total_bytes(&actual),
            expected.len()
        )));
    }
    let total = expected_bytes.max(1);
    let mut done = 0u64;
    for Extracted { file, host_relative } in expected {
        cancel.check()?;
        let host = folder.join(host_relative);
        if !host.is_file() {
            return Err(HelperError::user(format!("missing after extraction: {}", file.path)));
        }
        if fs::metadata(&host)?.len() != file.size {
            return Err(HelperError::user(format!("size differs: {}", file.path)));
        }
        if Some(image_tree::hash_host(&host)?) != source_hash(&file.path)? {
            return Err(HelperError::user(format!("content differs: {}", file.path)));
        }
        done += file.size;
        output::progress("verify", done as f64 * 100.0 / total as f64);
    }
    Ok(())
}

// ---------------------------------------------------------------- pack

/// A game folder (an extracted Xbox / Xbox 360 disc) back into an XISO (extract-xiso's layout), then audited
/// and compared with the folder: same files and sizes, and the SHA-256 of every file.
pub fn pack(input_dir: &str, output: &str, overwrite: bool, cancel: &CancelToken) -> Result<i32> {
    if !Path::new(input_dir).is_dir() {
        return Err(HelperError::user(format!("{input_dir} is not a folder")));
    }
    let source_text = full_path_text(input_dir).trim_end_matches(['\\', '/']).to_string();
    let source = PathBuf::from(&source_text);
    let target = full_path_text(output);
    let inside = format!("{source_text}{}", std::path::MAIN_SEPARATOR).to_lowercase();
    if target.to_lowercase().starts_with(&inside) {
        return Err(HelperError::user("the image cannot be written inside the folder it is made from"));
    }
    prepare_output(input_dir, output, overwrite)?;
    let expected = image_tree::from_folder(&source)?;
    if expected.is_empty() {
        return Err(HelperError::user("the folder holds no files"));
    }
    let partial = partial_file(output);
    try_delete(&partial);
    output::stages(2); // pack, verify
    let work = (|| -> Result<()> {
        output::progress("pack", 0.0);
        let total = image_tree::total_bytes(&expected);
        writer::pack_from_directory(&source, &partial, cancel, &mut bytes_progress("pack", total))?;
        cancel.check()?;
        if !partial.is_file() {
            return Err(HelperError::user("XISOSharp produced no output"));
        }

        output::phase("verify");
        let partial_text = partial.to_string_lossy().into_owned();
        let audit = audit_path(&partial_text, false)?;
        if !audit.is_valid {
            return Err(HelperError::user(format!(
                "the output failed the integrity audit: {}",
                join_first(&audit.issues, 5)
            )));
        }
        {
            let mut image = open_xiso(&partial_text)?;
            let problems = image_tree::compare(&expected, &image_tree::from_image(&mut image)?, 20);
            if !problems.is_empty() {
                return Err(HelperError::user(format!("the image does not match the folder: {}", problems.join("; "))));
            }
            let all = total.max(1);
            let mut done = 0u64;
            for file in &expected {
                cancel.check()?;
                let host = image_tree::host_path(&source, &file.path);
                if Some(image_tree::hash_host(&host)?) != image.hash_file(&file.path)? {
                    return Err(HelperError::user(format!("content differs: {}", file.path)));
                }
                done += file.size;
                output::progress("verify", done as f64 * 100.0 / all as f64);
            }
        }
        commit(&partial, output, overwrite)
    })();
    if let Err(error) = work {
        try_delete(&partial);
        return Err(error);
    }

    let output_bytes = file_length(output)?;
    output::done(|w| {
        w.string("output", &target);
        w.unsigned("files", expected.len() as u64);
        w.unsigned("outputBytes", output_bytes);
    });
    Ok(0)
}

// ---------------------------------------------------------------- zar

pub fn zar(input: &str, output: &str, overwrite: bool, cancel: &CancelToken) -> Result<i32> {
    let from_folder = Path::new(input).is_dir();
    if !from_folder {
        require_file(input)?;
    }
    prepare_output(input, output, overwrite)?;
    let partial = partial_file(output);
    try_delete(&partial);
    output::stages(2); // zar, verify
    let work = (|| -> Result<Option<Identity>> {
        let mut identity = None;
        let mut ratio = |ratio: f64| output::progress("zar", ratio * 100.0);
        output::progress("zar", 0.0);
        if from_folder {
            zar::pack_folder(Path::new(input), &partial, cancel, &mut ratio)?;
            if !partial.is_file() {
                return Err(HelperError::user("ZArchiveSharp produced no output"));
            }
            output::phase("verify");
            let expected = image_tree::from_folder(Path::new(input))?;
            let mut archive = ZarReader::open(&partial)?;
            let problems = image_tree::compare(&expected, &image_tree::from_zar(&archive)?, 20);
            if !problems.is_empty() {
                return Err(HelperError::user(format!(
                    "the archive does not match the folder: {}",
                    problems.join("; ")
                )));
            }
            let total = image_tree::total_bytes(&expected).max(1);
            let mut done = 0u64;
            for file in &expected {
                let host = image_tree::host_path(Path::new(input), &file.path);
                if Some(image_tree::hash_host(&host)?) != archive.hash_file(&file.path)? {
                    return Err(HelperError::user(format!("content differs: {}", file.path)));
                }
                done += file.size;
                output::progress("verify", done as f64 * 100.0 / total as f64);
            }
        } else {
            let kind = detect(input)?;
            if kind != "iso" {
                return Err(HelperError::user(format!("zar needs a plain .iso image or a folder, not {kind}")));
            }
            let located = locate(input)?;
            identity = Some(identify_path(input, &located)?);
            let packed;
            {
                // The file itself, read from the partition on (as the original handed it to the packer).
                let mut image = open_file_partition(input, &located)?;
                packed = zar::create_from_image(&mut image, &partial, cancel, &mut ratio)?;
            }
            if !packed || !partial.is_file() {
                return Err(HelperError::user(format!("XISOSharp could not pack the ZArchive{}", library_detail())));
            }
            output::phase("verify");
            let issues = validate::validate_conversion(input, &partial.to_string_lossy(), cancel)?;
            if !issues.is_empty() {
                let shown: Vec<String> = issues.iter().take(5).map(|i| format!("{} {}", i.kind, i.path)).collect();
                return Err(HelperError::user(format!("the archive does not match the image: {}", shown.join("; "))));
            }
        }
        commit(&partial, output, overwrite)?;
        Ok(identity)
    })();
    let identity = match work {
        Ok(identity) => identity,
        Err(error) => {
            try_delete(&partial);
            return Err(error);
        }
    };

    let output_bytes = file_length(output)?;
    output::done(|w| {
        w.string("output", &full_path_text(output));
        w.unsigned("outputBytes", output_bytes);
        if let Some(identity) = &identity {
            identity.write(w);
        }
    });
    Ok(0)
}

// ---------------------------------------------------------------- chd

pub fn chd(input: &str, output: &str, overwrite: bool, cancel: &CancelToken) -> Result<i32> {
    require_file(input)?;
    let kind = detect(input)?;
    if kind != "iso" {
        return Err(HelperError::user(format!("chd needs a plain .iso image, not {kind}")));
    }
    let located = locate(input)?;
    let identity = identify_path(input, &located)?;
    prepare_output(input, output, overwrite)?;
    let partial = partial_file(output);
    try_delete(&partial);
    let mut temp: Option<PathBuf> = None;
    let work = (|| -> Result<std::collections::BTreeMap<String, u64>> {
        // The CHD holds the optimized game partition (as XISO Studio does): a Redump or unoptimized image is
        // rewritten (and verified) first, next to the output.
        let mut source = PathBuf::from(input);
        let rewrite = located.is_redump() || !is_optimized_path(input)?;
        output::stages(if rewrite { 4 } else { 2 }); // [trim, verify,] chd, verify
        if rewrite {
            let full = full_path(output);
            let name = file_name(&full);
            let (stem, _) = split_extension(&name);
            let path = parent_of(&full).join(format!("{stem}{PARTIAL_MARKER}-source.iso"));
            temp = Some(path.clone());
            rewrite_verified(input, &located, &path, "trim", cancel)?;
            source = path;
        }

        output::progress("chd", 0.0);
        let codecs = chd_io::encode_dvd(&source, &partial, cancel, &mut |index, count| {
            if count > 0 {
                output::progress("chd", (index + 1) as f64 * 100.0 / count as f64);
            }
        })?;
        if !partial.is_file() {
            return Err(HelperError::user("CHDSharp produced no output"));
        }
        verify_chd(&partial, cancel)?;

        // Same file tree on both sides (the deep check above already proved the bytes match the encoder's input).
        {
            let mut source_image = open_xiso(&source.to_string_lossy())?;
            let mut chd_image = Xiso::open(chd_io::open_dvd(&partial)?, &file_name(&partial))?;
            let problems = image_tree::compare(
                &image_tree::from_image(&mut source_image)?,
                &image_tree::from_image(&mut chd_image)?,
                20,
            );
            if !problems.is_empty() {
                return Err(HelperError::user(format!("the CHD does not match the image: {}", problems.join("; "))));
            }
        }
        commit(&partial, output, overwrite)?;
        Ok(codecs)
    })();
    if let Some(temp) = &temp {
        try_delete(temp);
    }
    let codecs = match work {
        Ok(codecs) => codecs,
        Err(error) => {
            try_delete(&partial);
            return Err(error);
        }
    };

    let (input_bytes, output_bytes) = (file_length(input)?, file_length(output)?);
    output::done(|w| {
        w.string("output", &full_path_text(output));
        w.unsigned("inputBytes", input_bytes);
        w.unsigned("outputBytes", output_bytes);
        w.object("hunkCodecs", |c| {
            for (codec, count) in &codecs {
                c.unsigned(codec, *count);
            }
        });
        identity.write(w);
    });
    Ok(0)
}

/// Full CHD check: every hunk decompressed and the SHA-1 / MD5 compared with the header.
fn verify_chd(path: &Path, cancel: &CancelToken) -> Result<()> {
    output::phase("verify");
    match chd_io::check_file(path, cancel, &mut |percent| output::progress("verify", percent))? {
        Ok(()) => Ok(()),
        Err(text) => Err(HelperError::user(format!("the CHD failed verification: {text}"))),
    }
}

// ---------------------------------------------------------------- read

/// The most a single `read` returns (the caller asks for more in further reads).
pub const MAX_READ_BYTES: u64 = 1 << 20;

/// Digits only, as `NumberStyles.None` parses: no sign, no spaces.
fn parse_whole(text: &str, max: u64) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok().filter(|&value| value <= max)
}

/// A slice of any CHD's decompressed image (CD, DVD, GD-ROM, ...), base64 in the done line: PlayOut reads a
/// disc's file system through it (a PS2 / PlayStation / PSP serial for its texture packs). A CD's image is its
/// frames of 2448 bytes (2352 sector + 96 subcode); a DVD's its 2048-byte sectors. Past the end, fewer bytes
/// (or none).
pub fn read(input: &str, offset_text: &str, length_text: &str, _cancel: &CancelToken) -> Result<i32> {
    require_file(input)?;
    let Some(offset) = parse_whole(offset_text, i64::MAX as u64) else {
        return Err(HelperError::user("read: the offset must be a whole number of bytes"));
    };
    let length = match parse_whole(length_text, i32::MAX as u64) {
        Some(length) if (1..=MAX_READ_BYTES).contains(&length) => length,
        _ => return Err(HelperError::user(format!("read: the length must be 1 to {MAX_READ_BYTES} bytes"))),
    };
    let path = Path::new(input);
    if !chd_io::is_chd_file(path) {
        return Err(HelperError::user("read needs a CHD file"));
    }
    let invalid = |text: &str| HelperError::user(format!("not a valid CHD: {text}"));
    let classification = chd_io::classify(path).map_err(invalid)?;
    let mut chd = chd_io::open(path).map_err(invalid)?;
    if chd.header().has_parent() {
        return Err(HelperError::user("the CHD needs its parent CHD, which read does not open"));
    }
    let unit_bytes = chd_io::unit_bytes(&mut chd);
    let mut stream = chd_io::ChdStream::new(chd);
    let total = stream.len();
    let count = total.saturating_sub(offset).min(length);
    let mut data = vec![0u8; count as usize];
    if count > 0 {
        stream
            .read_exact_at(offset, &mut data)
            .map_err(|e| HelperError::user(format!("the CHD could not be read: {}", chd_io::message(&e))))?;
    }

    output::done(|w| {
        w.string("classification", classification.unwrap_or("unknown"));
        w.unsigned("unitBytes", unit_bytes as u64);
        w.unsigned("imageBytes", total);
        w.unsigned("offset", offset);
        w.unsigned("length", count);
        w.string("data", &base64::engine::general_purpose::STANDARD.encode(&data));
    });
    Ok(0)
}

// ---------------------------------------------------------------- toiso

pub fn to_iso(input: &str, output: &str, overwrite: bool, cancel: &CancelToken) -> Result<i32> {
    require_file(input)?;
    let kind = detect(input)?;
    prepare_output(input, output, overwrite)?;
    let partial = partial_file(output);
    try_delete(&partial);
    let work = (|| -> Result<()> {
        // A CHD is checked whole first: verify, toiso, verify. The others: toiso, verify.
        output::stages(if kind == "chd" { 3 } else { 2 });
        if kind != "chd" {
            output::progress("toiso", 0.0);
        }
        match kind {
            "chd" => {
                verify_chd(Path::new(input), cancel)?;
                let mut image = chd_io::open_dvd(Path::new(input))?;
                copy_with_progress(&mut image, &partial, "toiso", cancel)?;
                output::phase("verify");
                let partial_text = partial.to_string_lossy().into_owned();
                let audit = audit_path(&partial_text, false)?;
                if !audit.is_valid {
                    return Err(HelperError::user(format!(
                        "the output failed the integrity audit: {}",
                        join_first(&audit.issues, 5)
                    )));
                }
                let mut written = open_xiso(&partial_text)?;
                let mut source = Xiso::open(image, &file_name(Path::new(input)))?;
                let problems = image_tree::compare(
                    &image_tree::from_image(&mut source)?,
                    &image_tree::from_image(&mut written)?,
                    20,
                );
                if !problems.is_empty() {
                    return Err(HelperError::user(format!("the ISO does not match the CHD: {}", problems.join("; "))));
                }
            }
            "zar" => {
                {
                    let mut archive = ZarReader::open(Path::new(input))?;
                    zar::convert_to_iso(&mut archive, &partial, cancel, &mut generic_progress("toiso"))?;
                }
                verify_image_against_source(input, &partial, false, cancel)?;
            }
            "cso" => {
                ciso::decompress_to_iso(input, &partial, cancel, &mut generic_progress("toiso"))?;
                verify_image_against_source(input, &partial, false, cancel)?;
            }
            "cci" => {
                cci::decompress_to_iso(input, &partial, cancel, &mut generic_progress("toiso"))?;
                verify_image_against_source(input, &partial, false, cancel)?;
            }
            other => {
                return Err(HelperError::user(format!("toiso needs a .chd, .zar, .cso or .cci file, not {other}")));
            }
        }
        commit(&partial, output, overwrite)
    })();
    if let Err(error) = work {
        try_delete(&partial);
        return Err(error);
    }

    let output_bytes = file_length(output)?;
    output::done(|w| {
        w.string("output", &full_path_text(output));
        w.unsigned("outputBytes", output_bytes);
    });
    Ok(0)
}

fn copy_with_progress(source: &mut Image, target: &Path, phase: &str, cancel: &CancelToken) -> Result<()> {
    let mut destination = std::io::BufWriter::with_capacity(1 << 20, File::create(target)?);
    let mut buffer = vec![0u8; 1 << 20];
    let total = source.len();
    let mut copied = 0u64;
    loop {
        let read = source.read_at(copied, &mut buffer)?;
        if read == 0 {
            break;
        }
        cancel.check()?;
        destination.write_all(&buffer[..read])?;
        copied += read as u64;
        if total > 0 {
            output::progress(phase, copied as f64 * 100.0 / total as f64);
        }
    }
    destination.flush()?;
    Ok(())
}

// ---------------------------------------------------------------- info

pub fn info(input: &str) -> Result<i32> {
    require_file(input)?;
    let kind = detect(input)?;
    let size = file_length(input)?;
    match kind {
        "zar" => {
            let archive = ZarReader::open(Path::new(input))?;
            let names: Vec<String> = archive.list()?.iter().map(|e| e.path.trim_start_matches('/').to_string()).collect();
            let platform = platform_from_names(names.iter().map(String::as_str));
            output::done(|w| {
                w.string("format", "zar");
                w.unsigned("sizeBytes", size);
                w.string_or_null("platform", platform);
            });
            Ok(0)
        }
        "iso" => {
            let located = locate(input)?;
            let identity = identify_path(input, &located)?;
            let optimized = !located.is_redump() && is_optimized_path(input)?;
            output::done(|w| {
                w.string("format", if located.is_redump() { "redump" } else { "xiso" });
                w.unsigned("sizeBytes", size);
                w.boolean("optimized", optimized);
                w.unsigned("partitionOffset", located.partition_offset());
                identity.write(w);
            });
            Ok(0)
        }
        "chd" | "cso" | "cci" => {
            let mut image = if kind == "chd" { chd_io::open_dvd(Path::new(input))? } else { source::open_image_stream(input)? };
            let volume = reader::get_volume_info(&mut image, None)?;
            if !volume.is_valid {
                return Err(HelperError::user(format!("no Xbox file system inside the {kind}")));
            }
            let located = Located { volume: volume.clone(), skip_sectors: None };
            let optimized = !located.is_redump() && reader::is_optimized_image(&mut image, None)?;
            let image_bytes = image.len();
            let mut xiso = Xiso::with_volume(image, &file_name(Path::new(input)), volume);
            let identity = identify(&mut xiso, &located);
            output::done(|w| {
                w.string("format", kind);
                w.unsigned("sizeBytes", size);
                w.unsigned("imageBytes", image_bytes);
                w.boolean("optimized", optimized);
                w.boolean("redump", located.is_redump());
                identity.write(w);
            });
            Ok(0)
        }
        other => Err(HelperError::user(format!("not a supported Xbox image ({other})"))),
    }
}

// ---------------------------------------------------------------- identification

/// XGD generation, platform and title of an image.
pub struct Identity {
    xgd: Option<u32>,
    platform: Option<&'static str>,
    disc_format: &'static str,
    title_id: Option<String>,
    title_name: Option<String>,
}

impl Identity {
    pub fn write(&self, w: &mut JsonObject) {
        match self.xgd {
            Some(xgd) => w.unsigned("xgd", xgd as u64),
            None => w.null("xgd"),
        }
        w.string_or_null("platform", self.platform);
        w.string("discFormat", self.disc_format);
        w.string_or_null("titleId", self.title_id.as_deref());
        w.string_or_null("titleName", self.title_name.as_deref());
    }
}

fn identify_path(path: &str, located: &Located) -> Result<Identity> {
    let mut image = open_partition(path, located)?;
    Ok(identify(&mut image, located))
}

fn identify(image: &mut Xiso, located: &Located) -> Identity {
    let mut xgd = match located.volume.disc_format {
        "XGD1" => Some(1),
        "GLOBAL (XGD2)" | "XGD2 Hybrid" => Some(2),
        "XGD3" => Some(3),
        _ => None,
    };
    if xgd.is_none() {
        if let Some(skip) = located.skip_sectors {
            xgd = Some(match skip as u64 * SECTOR_SIZE {
                0x1830_0000 => 1,
                0x0208_0000 => 3,
                _ => 2,
            });
        }
    }

    let mut platform = match xgd {
        Some(1) => Some("xbox"),
        Some(2 | 3) => Some("xbox360"),
        _ => None,
    };
    let (mut title_id, mut title_name) = (None, None);
    // a damaged or fake executable: fall back to the root names and the layout
    if let Ok(Some(title)) = title::get_title_info(image) {
        title_id = Some(title.title_id_hex());
        let name = title.title_name.trim();
        title_name = (!name.is_empty()).then(|| name.to_string());
        platform = Some(if title.kind == TitleKind::Xex { "xbox360" } else { "xbox" });
    }

    if title_id.is_none() {
        // keep the layout's answer when the root cannot be listed
        if let Ok(root) = image.list_directory("/") {
            platform = platform_from_names(root.iter().map(|e| e.name.as_str())).or(platform);
        }
    }

    Identity { xgd, platform, disc_format: located.volume.disc_format, title_id, title_name }
}

fn platform_from_names<'a>(root_names: impl Iterator<Item = &'a str>) -> Option<&'static str> {
    let names: std::collections::HashSet<String> = root_names.map(str::to_lowercase).collect();
    if names.contains("default.xex") {
        Some("xbox360")
    } else if names.contains("default.xbe") {
        Some("xbox")
    } else {
        None
    }
}

/// Finds the XDVDFS game partition: the plain, XGD1, XGD2, XGD2-Hybrid and XGD3 offsets are probed; for a
/// Redump dump whose video partition has a non-standard size, the Redump size and video tables give it.
fn locate(iso: &str) -> Result<Located> {
    let mut image = source::open_image_stream(iso)?;
    let volume = reader::get_volume_info(&mut image, None)?;
    if volume.is_valid {
        return Ok(Located { volume, skip_sectors: None });
    }

    if let Some(redump_type) = xgd::redump_iso_type_by_size(file_length(iso)?) {
        // fall back to the Redump type when the video partition cannot be read
        let video_type = File::open(iso)
            .and_then(Image::from_file)
            .and_then(|mut file| xgd::video_type(&mut file, redump_type))
            .unwrap_or(None);
        let xiso_type = match video_type {
            Some(video) => xgd::xiso_type_from_video(video),
            None => xgd::xgd_type(redump_type),
        };
        if let Some(xiso_type) = xiso_type.filter(|&t| t < xgd::XISO_OFFSET.len()) {
            let skip = (xgd::XISO_OFFSET[xiso_type] / SECTOR_SIZE) as u32;
            let shifted = reader::get_volume_info(&mut image, Some(skip))?;
            if shifted.is_valid {
                return Ok(Located { volume: shifted, skip_sectors: Some(skip) });
            }
        }
    }

    Err(HelperError::user("not an Xbox or Xbox 360 disc image (no XDVDFS file system found)"))
}

/// iso, cso, cci, zar, chd, god or unknown (by content, falling back on the extension).
fn detect(path: &str) -> Result<&'static str> {
    if chd_io::is_chd_file(Path::new(path)) {
        return Ok("chd");
    }
    if path.to_lowercase().ends_with(".zar") {
        return Ok("zar");
    }
    Ok(match source::try_detect(path)? {
        Some(ImageFormat::Ciso | ImageFormat::SplitCiso) => "cso",
        Some(ImageFormat::Cci | ImageFormat::SplitCci) => "cci",
        Some(ImageFormat::Zar) => "zar",
        Some(ImageFormat::God) => "god",
        _ => "iso",
    })
}

/// A view of the game partition as a plain XISO: the volume as it reads from the partition's start.
fn partition_volume(located: &Located) -> VolumeInfo {
    VolumeInfo { disc_lseek: 0, header_offset: HEADER_OFFSET, ..located.volume.clone() }
}

/// The image's game partition as a plain-XISO stream (a Redump image is read from its partition on).
fn open_partition(path: &str, located: &Located) -> Result<Xiso> {
    let name = file_name(Path::new(path));
    if !located.is_redump() {
        return Ok(Xiso::with_volume(source::open_image_stream(path)?, &name, located.volume.clone()));
    }
    open_file_partition(path, located)
}

/// The file at `path` itself (no container handling), read from the game partition on.
fn open_file_partition(path: &str, located: &Located) -> Result<Xiso> {
    let name = file_name(Path::new(path));
    let file = File::open(path)?;
    let length = file.metadata()?.len();
    let offset = located.partition_offset();
    if offset == 0 {
        return Ok(Xiso::with_volume(Image::new(Box::new(file), length), &name, located.volume.clone()));
    }
    let stream = OffsetStream::new(file, offset)?;
    Ok(Xiso::with_volume(Image::new(Box::new(stream), length.saturating_sub(offset)), &name, partition_volume(located)))
}

/// An image file (any container) with its volume found by probing.
fn open_xiso(path: &str) -> Result<Xiso> {
    Xiso::open(source::open_image_stream(path)?, &file_name(Path::new(path)))
}

fn open_image(path: &str, kind: &str) -> Result<Xiso> {
    match kind {
        "chd" => Xiso::open(chd_io::open_dvd(Path::new(path))?, &file_name(Path::new(path))),
        "iso" => open_partition(path, &locate(path)?),
        "cso" | "cci" => open_xiso(path),
        other => Err(HelperError::user(format!("not a supported Xbox image ({other})"))),
    }
}

fn is_optimized_path(path: &str) -> Result<bool> {
    let mut image = source::open_image_stream(path)?;
    Ok(reader::is_optimized_image(&mut image, None)?)
}

/// The integrity audit of the image file at `path` (XISOSharp's `AuditXiso`): what is wrong with the
/// image is in the result; a file that cannot be opened or read is an error.
fn audit_path(path: &str, require_optimized: bool) -> Result<reader::AuditResult> {
    let mut image = source::open_image_stream(path)?;
    reader::audit(&mut image, require_optimized)
}

// ---------------------------------------------------------------- progress

/// Byte progress of rewrite / unpack events against the image's total file bytes.
fn bytes_progress(phase: &str, total: u64) -> impl FnMut(ProgressEvent) + '_ {
    let mut done = 0u64;
    move |event| {
        if total == 0 {
            return;
        }
        match event {
            ProgressEvent::FileAdded { size, .. } => {
                done += size;
                output::progress(phase, done as f64 * 100.0 / total as f64);
            }
            ProgressEvent::FileProgress { size, .. } => {
                output::progress(phase, (done + size) as f64 * 100.0 / total as f64);
            }
            ProgressEvent::FileCount { .. } | ProgressEvent::ImageProgress { .. } => {}
        }
    }
}

/// Container progress: per-sector FileAdded against a FileCount total, or FileProgress bytes.
fn generic_progress(phase: &str) -> impl FnMut(ProgressEvent) + '_ {
    let mut sectors = 0u64;
    move |event| match event {
        ProgressEvent::FileCount { count } => sectors = count,
        ProgressEvent::FileAdded { sector, .. } if sectors > 0 => {
            output::progress(phase, sector as f64 * 100.0 / sectors as f64);
        }
        ProgressEvent::FileProgress { size, count } if count > 0 => {
            output::progress(phase, size as f64 * 100.0 / count as f64);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------- files

fn require_file(path: &str) -> Result<()> {
    if Path::new(path).is_file() {
        Ok(())
    } else {
        Err(HelperError::user(format!("{path} not found")))
    }
}

fn file_length(path: &str) -> Result<u64> {
    Ok(fs::metadata(path)?.len())
}

/// The absolute, normalized form of a path (`Path.GetFullPath`).
fn full_path(path: &str) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path))
}

fn full_path_text(path: &str) -> String {
    full_path(path).to_string_lossy().into_owned()
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn parent_of(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

/// ("game", ".iso") of "game.iso": the extension starts at the last dot, and a name ending in a dot has none.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot + 1 == name.len() => (&name[..dot], ""),
        Some(dot) => (&name[..dot], &name[dot..]),
        None => (name, ""),
    }
}

fn is_empty_dir(path: &Path) -> Result<bool> {
    Ok(fs::read_dir(path)?.next().is_none())
}

fn same_path(a: &str, b: &str) -> bool {
    full_path_text(a).to_lowercase() == full_path_text(b).to_lowercase()
}

fn prepare_output(input: &str, output: &str, overwrite: bool) -> Result<()> {
    if same_path(input, output) {
        return Err(HelperError::user("the output would replace the source"));
    }
    if Path::new(output).is_dir() {
        return Err(HelperError::user(format!("{output} is a folder")));
    }
    if Path::new(output).is_file() && !overwrite {
        return Err(HelperError::user(format!("{output} already exists (pass --overwrite to replace it)")));
    }
    fs::create_dir_all(parent_of(&full_path(output)))?;
    Ok(())
}

/// "game.iso" -> "game.playout-partial.iso": keeps the extension formats are detected by.
fn partial_file(output: &str) -> PathBuf {
    let full = full_path(output);
    let name = file_name(&full);
    let (stem, extension) = split_extension(&name);
    parent_of(&full).join(format!("{stem}{PARTIAL_MARKER}{extension}"))
}

/// The verified partial takes the output's name. Without --overwrite an output that appeared while the work
/// ran (it was checked to be absent first) is never replaced: the partial goes and the run fails.
fn commit(partial: &Path, output: &str, overwrite: bool) -> Result<()> {
    let final_path = full_path(output);
    let appeared = || HelperError::user(format!("{output} appeared during the conversion"));
    if overwrite {
        fs::rename(partial, &final_path)?;
        return Ok(());
    }
    if final_path.exists() {
        try_delete(partial);
        return Err(appeared());
    }
    // A hard link never replaces an existing file, so an output that appears right now is kept.
    match fs::hard_link(partial, &final_path) {
        Ok(()) => {
            try_delete(partial);
            Ok(())
        }
        Err(_) if final_path.exists() => {
            try_delete(partial);
            Err(appeared())
        }
        // No hard links on this file system: rename (the name was free a moment ago).
        Err(_) => Ok(fs::rename(partial, &final_path)?),
    }
}

fn try_delete(path: &Path) {
    // a file that stays is left for PlayOut's partial-file cleanup
    if path.is_file() {
        let _ = fs::remove_file(path);
    }
}

fn try_delete_dir(path: &Path) {
    if path.is_dir() {
        let _ = fs::remove_dir_all(path);
    }
}

/// Reads a whole small file (tests and diagnostics).
#[cfg(test)]
fn read_all(path: &Path) -> Vec<u8> {
    let mut data = Vec::new();
    if let Ok(mut file) = File::open(path) {
        let _ = file.read_to_end(&mut data);
    }
    data
}

#[cfg(test)]
mod tests;
