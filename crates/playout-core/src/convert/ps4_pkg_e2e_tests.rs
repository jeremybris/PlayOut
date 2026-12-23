// A real package, unpacked: PLAYOUT_PS4_PKG names a fake PS4 package and PLAYOUT_PS4_OUT a scratch folder (the game
// folder is made inside it and left there for a look). Skipped unless both are set.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use super::ps4_pkg::{unpack_ps4_pkg, UnpackOptions, UnpackProgress};

/// Files and bytes below `dir`.
fn walk(dir: &Path) -> (u64, u64) {
    let mut files = 0;
    let mut bytes = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if e.file_type().unwrap().is_dir() {
            let (f, b) = walk(&p);
            files += f;
            bytes += b;
        } else {
            files += 1;
            bytes += std::fs::metadata(&p).unwrap().len();
        }
    }
    (files, bytes)
}

fn names(dir: &Path) -> String {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(", ")
}

// --- PS4 package unpacking against a real package ---

#[tokio::test]
async fn unpacks_the_game_folder() {
    let (Some(pkg), Some(out_root)) = (
        std::env::var_os("PLAYOUT_PS4_PKG").filter(|v| !v.is_empty()),
        std::env::var_os("PLAYOUT_PS4_OUT").filter(|v| !v.is_empty()),
    ) else {
        return;
    };
    let out = PathBuf::from(out_root).join("game");
    if out.exists() {
        std::fs::remove_dir_all(&out).unwrap();
    }
    let started = Instant::now();
    let reports = Arc::new(AtomicU64::new(0));
    let result = unpack_ps4_pkg(
        PathBuf::from(pkg),
        &out,
        UnpackOptions {
            signal: None,
            on_progress: Some(Arc::new(move |p: UnpackProgress| {
                if (reports.fetch_add(1, Ordering::SeqCst) + 1) % 40 == 0 {
                    println!("progress {:.1}%", 100.0 * p.done as f64 / p.total as f64);
                }
            })),
        },
    )
    .await
    .unwrap();
    println!(
        "{}: {} files, {:.2} GiB in {:.0} s",
        result.header.content_id,
        result.files,
        result.bytes as f64 / 2f64.powi(30),
        started.elapsed().as_secs_f64()
    );
    println!("top level: {}", names(&out));
    println!("sce_sys: {}", names(&out.join("sce_sys")));
    let (files, bytes) = walk(&out);
    println!("on disk: {files} files, {bytes} bytes");
    assert!(out.join("eboot.bin").exists());
    assert!(out.join("sce_sys").join("param.sfo").exists());
    let mut elf = [0u8; 4];
    let mut fh = std::fs::File::open(out.join("eboot.bin")).unwrap();
    let _ = fh.read(&mut elf).unwrap();
    drop(fh);
    println!("eboot.bin starts {}", hex::encode(elf));
    assert_eq!(files, result.files);
}
