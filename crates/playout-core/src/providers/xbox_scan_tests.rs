// Port of src/main/providers/xbox.scan.test.ts.
//
// The TS test mocked `runPowerShellJson` of the powershell module; the provider takes it as a seam here
// (`XboxProvider::with_powershell`).

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;
use playout_shared::defaults::default_settings;
use serde_json::{json, Value};

use super::types::{GameProvider, ScanContext};
use super::xbox::{RunPowerShellJson, XboxProvider};
use crate::logger::Logger;
use crate::system::powershell::RunPowerShellJsonOptions;

fn context() -> ScanContext {
    ScanContext {
        settings: default_settings(),
        log: Logger::silent(),
        resources_dir: PathBuf::new(),
        progress: Arc::new(|_found: usize, _message: Option<&str>| {}),
    }
}

/// `runPowerShellJson.mockResolvedValue(answer)`.
fn provider_answering(answer: Option<Value>) -> XboxProvider {
    let run: RunPowerShellJson =
        Arc::new(move |_script: String, _options: RunPowerShellJsonOptions| {
            let answer = answer.clone();
            async move { answer }.boxed()
        });
    XboxProvider::with_powershell(run)
}

// describe('xbox scan failures')

#[tokio::test]
async fn throws_when_the_enumeration_gives_no_answer_so_the_merge_keeps_the_installed_games() {
    let provider = provider_answering(None);
    let err = provider
        .scan_installed(&context())
        .await
        .expect_err("no answer is a failed scan");
    assert!(err.to_string().contains("Xbox packages"), "{err}");
}

#[tokio::test]
async fn still_reports_no_games_when_the_packages_listed_are_not_games() {
    let provider = provider_answering(Some(json!({
        "name": "Microsoft.WindowsCalculator",
        "packageFamilyName": "Microsoft.WindowsCalculator_8wekyb3d8bbwe",
        "packageFullName": "Microsoft.WindowsCalculator_11.0_x64__8wekyb3d8bbwe",
        "publisher": "CN=Microsoft Corporation",
        "installLocation": "C:\\Program Files\\WindowsApps\\Calculator",
        "signatureKind": "Store",
        "hasGameConfig": false,
        "protocols": ["calculator"]
    })));
    assert_eq!(
        provider.scan_installed(&context()).await.expect("a scan"),
        Vec::new()
    );
}
