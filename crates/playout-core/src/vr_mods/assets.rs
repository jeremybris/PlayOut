// Which file of a VR mod's GitHub release PlayOut downloads. A Windows build (zip, 7z, a program) is picked the way
// a recompilation's is (recomp/assets.rs); VR mods also ship plain files a game or UEVR loads (a .dll, an .asi, a
// .pak, a .uevrz profile), kept as they are. Phone / headset builds (.apk), other systems, sources, checksums and
// archives PlayOut cannot unpack (.rar, tarballs) are never picked: then the mod has no download here and its page
// is offered instead.

use std::sync::LazyLock;

use regex::Regex;

use crate::convert::god::locale_compare;
use crate::recomp::assets::{
    is_installer_name, not_a_build, not_for_windows, pick_windows_asset, AssetHint, PickedAsset,
    ReleaseAsset, ReleaseAssetLike,
};

/// Files a VR mod may ship that PlayOut keeps as they are, best first.
const PLAIN_FILES: &[&str] = &[
    ".uevrz", ".pak", ".dll", ".asi", ".utoc", ".ucas", ".lua", ".ini", ".cfg",
];

/// Archives PlayOut cannot unpack. (`(?i-u:...)`: a JS `/i` ignores case for ASCII letters only here.)
static UNSUPPORTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.(?i-u:rar|tar|gz|tgz|bz2|xz|zst)$").expect("constant pattern"));

/// The place of a file's ending in [`PLAIN_FILES`]; None when it is not one of them.
fn rank(name: &str) -> Option<usize> {
    let n = name.to_lowercase();
    PLAIN_FILES.iter().position(|ext| n.ends_with(ext))
}

/// The file PlayOut would download from a release, or None when it has none it can keep.
pub fn pick_vr_asset<A: ReleaseAssetLike>(
    assets: &[A],
    hint: &AssetHint,
) -> Option<PickedAsset<A>> {
    if let Some(windows) = pick_windows_asset(assets, hint) {
        return Some(windows);
    }
    let mut plain: Vec<(usize, &A)> = assets
        .iter()
        .filter(|a| {
            !UNSUPPORTED.is_match(a.name()) && !not_a_build(a.name()) && !not_for_windows(a.name())
        })
        .filter_map(|a| rank(a.name()).map(|rank| (rank, a)))
        .collect();
    plain.sort_by(|(ra, a), (rb, b)| ra.cmp(rb).then_with(|| locale_compare(a.name(), b.name())));
    plain.first().map(|(_, asset)| PickedAsset {
        asset: (*asset).clone(),
        installer: is_installer_name(asset.name()),
    })
}

/// Whether a release has a file PlayOut can download for a VR mod.
pub fn has_vr_asset(assets: &[ReleaseAsset], tag: &str) -> bool {
    pick_vr_asset(
        assets,
        &AssetHint {
            tag: Some(tag.to_string()),
            ..Default::default()
        },
    )
    .is_some()
}
