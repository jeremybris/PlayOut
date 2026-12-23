use super::*;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|a| a.to_string()).collect()
}

#[test]
fn passes_what_dist_understands_on_to_it() {
    let options = Options::parse(&args(&["--archive", "--out", "D:/x"])).unwrap();
    assert_eq!(options.out, Some(PathBuf::from("D:/x")));
    assert_eq!(
        options.dist_args,
        ["--archive", "--out", "D:/x", "--installer-project"]
    );
    assert!(crate::dist::Options::parse(&options.dist_args).is_ok());
    assert!(Options::parse(&args(&["--out"])).is_err());
    // A program of an earlier build could be of another version, or name the builder's folders.
    assert!(Options::parse(&args(&["--no-build"])).is_err());
    // A Linux package has no installer.
    assert!(Options::parse(&args(&["--target", "x86_64-unknown-linux-gnu"])).is_err());
}

#[test]
fn the_tool_is_pinned_to_one_version() {
    let folder = crate::assets_dir(&crate::workspace_root()).join("installer-tool");
    let read = |name: &str| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(folder.join(name)).unwrap()).unwrap()
    };
    let wanted = read("package.json")["devDependencies"]["electron-builder"].clone();
    assert!(wanted
        .as_str()
        .is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit())));
    assert_eq!(
        read("package-lock.json")["packages"]["node_modules/electron-builder"]["version"],
        wanted
    );
}

// The installer's additions name the same marker file as the package and the program do, and keep the original script.
#[test]
fn the_script_removes_the_portable_marker() {
    let build = crate::assets_dir(&crate::workspace_root()).join("build");
    let script = std::fs::read_to_string(build.join("installer-rust.nsh")).unwrap();
    let marker = crate::dist::PORTABLE_MARKER.replace('/', "\\");
    assert!(script.contains(&format!("Delete \"$INSTDIR\\{marker}\"")));
    assert!(script.contains("!include \"${__FILEDIR__}\\installer.nsh\""));
    assert!(build.join("installer.nsh").is_file());
}
