use super::google_drive::{drive_file_url, drive_listing_url, parse_drive_listing, DriveFile};

/// Two entries as Drive's embedded folder view writes them (shape checked against a live listing, 2026-11-14).
const LISTING: &str = concat!(
    r#"<div class="flip-entries">"#,
    r#"<div class="flip-entry" id="entry-1nsn6wUOuIv5W5ZEbXKe5nGqR7K0vlXyF" tabindex="0" role="link"><div class="flip-entry-info">"#,
    r#"<a href="https://drive.google.com/drive/folders/1nsn6wUOuIv5W5ZEbXKe5nGqR7K0vlXyF" target="_blank"><div class="flip-entry-visual">"#,
    r#"<div aria-label="Folder" class="icon-color-1 drive-sprite-folder-grid-shared-icon"></div></div>"#,
    r#"<div class="flip-entry-title">cache</div></a></div><div class="flip-entry-last-modified"><div>4:35 am</div></div></div>"#,
    r#"<div class="flip-entry" id="entry-1BVE8GQ_pAawVnkjUQ5VTg1UnE3gzUFhs" tabindex="0" role="link"><div class="flip-entry-info">"#,
    r#"<a href="https://drive.google.com/file/d/1BVE8GQ_pAawVnkjUQ5VTg1UnE3gzUFhs/view?usp=drive_web" target="_blank">"#,
    r#"<div class="flip-entry-title">Tom &amp; Jerry&#39;s.dll</div></a></div></div>"#,
    r#"</div>"#
);

fn file(id: &str, name: &str, folder: bool) -> DriveFile {
    DriveFile {
        id: id.to_string(),
        name: name.to_string(),
        folder: folder.then_some(true),
    }
}

#[test]
fn lists_files_and_folders_telling_folders_apart_by_their_link() {
    assert_eq!(
        parse_drive_listing(LISTING),
        vec![
            file("1nsn6wUOuIv5W5ZEbXKe5nGqR7K0vlXyF", "cache", true),
            file(
                "1BVE8GQ_pAawVnkjUQ5VTg1UnE3gzUFhs",
                "Tom & Jerry's.dll",
                false
            ),
        ]
    );
}

#[test]
fn reads_each_entry_on_its_own_one_without_a_title_or_link_borrows_nothing_from_the_next() {
    let html = concat!(
        r#"<div id="entry-A"><div class="flip-entry-title">no-link.txt</div></div>"#,
        r#"<div id="entry-B"></div>"#,
        r#"<div id="entry-C"><a href="https://drive.google.com/drive/folders/C"></a><div class="flip-entry-title">sub</div></div>"#
    );
    assert_eq!(
        parse_drive_listing(html),
        vec![file("A", "no-link.txt", false), file("C", "sub", true)]
    );
}

#[test]
fn builds_the_listing_and_download_links() {
    assert_eq!(
        drive_listing_url("abc"),
        "https://drive.google.com/embeddedfolderview?id=abc"
    );
    assert_eq!(
        drive_file_url("x y"),
        "https://drive.usercontent.google.com/download?id=x%20y&export=download&confirm=t"
    );
}
