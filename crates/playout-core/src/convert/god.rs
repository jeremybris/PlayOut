//! Xbox 360 Games on Demand packages in a picked folder, for Convert's Games on Demand → ISO (Game Format Converter
//! 2.1.1's god_iso): an extension-less file that starts with an Xbox 360 package's magic (LIVE, PIRS or "CON ") and has
//! its "<name>.data" folder beside it, as the converter itself recognises one (is_god_header). The usual layout is
//! <title id>\00007000\<package> with <package>.data beside it; the folder picked may be any of those, and a game with
//! several discs has one package per disc. Looked for at most three folders down.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use futures::future::BoxFuture;
use futures::FutureExt;
use tokio::io::AsyncReadExt;

use crate::util::paths::lexical_normalize;

const MAGICS: [&[u8; 4]; 3] = [b"LIVE", b"PIRS", b"CON "];
/// The package's content type (big-endian, at 0x344): Games on Demand (0x7000) or an installed game (0x4000).
const GOD_TYPES: [u32; 2] = [0x7000, 0x4000];
const HEADER: usize = 0x348;
const MAX_DEPTH: usize = 3;

/// The converter's own test (is_god_header): the magic, and a disc-game content type.
async fn is_god_header(path: &Path) -> bool {
    let Ok(mut file) = tokio::fs::File::open(path).await else {
        return false;
    };
    let mut buf = vec![0u8; HEADER];
    let mut read = 0;
    while read < HEADER {
        match file.read(&mut buf[read..]).await {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(_) => return false,
        }
    }
    if read != HEADER {
        return false;
    }
    let content_type = u32::from_be_bytes([buf[0x344], buf[0x345], buf[0x346], buf[0x347]]);
    MAGICS.iter().any(|magic| buf[..4] == magic[..]) && GOD_TYPES.contains(&content_type)
}

/// `a.localeCompare(b)`: the collation order of the system's language ("a-b" before "a(b)", "a" before "B"), not the
/// code points'.
pub(crate) use playout_shared::collation::locale_compare;

/// Node's `path.extname` of a file name: from its last dot ('' when it has none, or only a leading one).
fn extname(name: &str) -> &str {
    match name.rfind('.') {
        None | Some(0) => "",
        Some(_) if name == ".." => "",
        Some(at) => &name[at..],
    }
}

/// The Games on Demand packages in `dir` and the folders below it, sorted by path (`depth`: how far below the picked
/// folder `dir` is; 0 when left out).
pub fn god_packages_in(dir: &Path, depth: Option<usize>) -> BoxFuture<'static, Vec<PathBuf>> {
    let dir = dir.to_path_buf();
    let depth = depth.unwrap_or(0);
    async move {
        // (name, is a folder, is a file), as `readdir(dir, { withFileTypes: true })` tells them.
        let mut entries: Vec<(String, bool, bool)> = Vec::new();
        let Ok(mut reader) = tokio::fs::read_dir(&dir).await else {
            return Vec::new();
        };
        loop {
            match reader.next_entry().await {
                Ok(Some(entry)) => {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let (folder, file) = match entry.file_type().await {
                        Ok(kind) => (kind.is_dir(), kind.is_file()),
                        Err(_) => (false, false),
                    };
                    entries.push((name, folder, file));
                }
                Ok(None) => break,
                Err(_) => return Vec::new(),
            }
        }
        let folders: HashSet<String> = entries
            .iter()
            .filter(|(_, folder, _)| *folder)
            .map(|(name, _, _)| name.to_lowercase())
            .collect();
        let mut found: Vec<PathBuf> = Vec::new();
        for (name, _, file) in &entries {
            if !*file
                || !extname(name).is_empty()
                || !folders.contains(&format!("{}.data", name.to_lowercase()))
            {
                continue;
            }
            let path = lexical_normalize(dir.join(name));
            if is_god_header(&path).await {
                found.push(path);
            }
        }
        if depth < MAX_DEPTH {
            for (name, folder, _) in &entries {
                if *folder && !name.to_lowercase().ends_with(".data") {
                    found.extend(god_packages_in(&dir.join(name), Some(depth + 1)).await);
                }
            }
        }
        // Array.prototype.sort is stable, and so is sort_by.
        found.sort_by(|a, b| locale_compare(&a.to_string_lossy(), &b.to_string_lossy()));
        found
    }
    .boxed()
}

/// The games among packages: a game's discs share the folder above their content-type folder (its title id, as in
/// <title id>\00007000\<package>). More than one: the picked folder holds several games.
pub fn god_games<P: AsRef<Path>>(packages: &[P]) -> usize {
    // Node's dirname: a path with no folder above it is '.'; a root is itself.
    fn dirname(path: &Path) -> PathBuf {
        match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
            Some(_) => PathBuf::from("."),
            None => path.to_path_buf(),
        }
    }
    packages
        .iter()
        .map(|p| {
            dirname(&dirname(p.as_ref()))
                .to_string_lossy()
                .to_lowercase()
        })
        .collect::<HashSet<String>>()
        .len()
}
