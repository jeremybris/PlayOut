// Port of src/main/system/uninstall.test.ts.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;

use super::registry::{ReadRegistryKeyOptions, RegistryHive, RegistryKey, RegistryView};
use super::uninstall::{ReadUninstallEntriesOptions, UninstallReader};

const COMPLETE: ReadUninstallEntriesOptions = ReadUninstallEntriesOptions {
    max_age_ms: None,
    complete: Some(true),
};

fn key(leaf: &str) -> RegistryKey {
    let sub = RegistryKey {
        leaf: leaf.to_string(),
        values: [(
            "DisplayName".to_string(),
            serde_json::from_value(leaf.into()).expect("a value"),
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    RegistryKey {
        leaf: leaf.to_string(),
        subkeys: vec![sub],
        ..Default::default()
    }
}

/// A reader over `read` instead of the registry (`readRegistryKey.mockImplementation`).
fn reader(
    read: impl Fn(RegistryHive, RegistryView) -> anyhow::Result<Option<RegistryKey>>
        + Send
        + Sync
        + 'static,
) -> UninstallReader {
    UninstallReader::new(Arc::new(
        move |hive: RegistryHive, _path: &'static str, options: ReadRegistryKeyOptions| {
            let answer = read(hive, options.view.expect("a view"));
            async move { answer }.boxed()
        },
    ))
}

fn named(hive: RegistryHive, view: RegistryView) -> Option<RegistryKey> {
    Some(key(&format!("{hive}-{view}")))
}

// describe('readUninstallEntries')

#[tokio::test]
async fn rejects_a_partial_read_when_a_complete_list_is_asked_for_but_still_serves_it_otherwise() {
    let reader = reader(|hive, view| {
        if hive == RegistryHive::Hklm && view == RegistryView::X86 {
            anyhow::bail!("timed out");
        }
        Ok(named(hive, view))
    });
    let err = reader.read_entries(COMPLETE).await.unwrap_err();
    assert!(err.to_string().contains("HKLM/x86"), "{err}");
    let entries = reader.read_entries(Default::default()).await.unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.key_name.as_str()).collect();
    assert_eq!(names, ["HKLM-x64", "HKCU-default"]);
}

#[tokio::test]
async fn treats_a_missing_uninstall_key_as_a_complete_empty_hive() {
    let reader = reader(|hive, view| {
        Ok(if hive == RegistryHive::Hkcu {
            None
        } else {
            named(hive, view)
        })
    });
    assert_eq!(reader.read_entries(COMPLETE).await.unwrap().len(), 2);
}

#[tokio::test]
async fn counts_no_answer_for_hklms_uninstall_key_it_always_exists_as_a_failed_read() {
    // run_power_shell_json answers None for empty or unparsable output, not only for a missing key.
    let reader = reader(|hive, view| {
        Ok(if hive == RegistryHive::Hklm && view == RegistryView::X86 {
            None
        } else {
            named(hive, view)
        })
    });
    let err = reader.read_entries(COMPLETE).await.unwrap_err();
    assert!(err.to_string().contains("HKLM/x86"), "{err}");
    assert_eq!(
        reader.read_entries(Default::default()).await.unwrap().len(),
        2
    );
}

// PORT-NOTE: added. A read goes on when its caller gives up, as the original's promise did.
#[tokio::test(start_paused = true)]
async fn finishes_a_read_whose_caller_gave_up() {
    let finished = Arc::new(AtomicUsize::new(0));
    let reader = UninstallReader::new(Arc::new({
        let finished = finished.clone();
        move |hive: RegistryHive, _path: &'static str, options: ReadRegistryKeyOptions| {
            let finished = finished.clone();
            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                finished.fetch_add(1, Ordering::SeqCst);
                Ok(named(hive, options.view.expect("a view")))
            }
            .boxed()
        }
    }));
    let given_up = tokio::time::timeout(
        Duration::from_millis(1),
        reader.read_entries(Default::default()),
    )
    .await;
    assert!(given_up.is_err());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(finished.load(Ordering::SeqCst), 3);
    // The next caller gets that same read.
    assert_eq!(reader.read_entries(COMPLETE).await.unwrap().len(), 3);
    assert_eq!(finished.load(Ordering::SeqCst), 3);
}
