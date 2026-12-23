//! `dialog.showOpenDialog`: the file and folder picker.
//!
//! rfd shows it, except when the caller names its button ("Create here"): rfd has no such option, so that one dialog
//! asks Windows itself.

use std::num::NonZeroIsize;
use std::path::{Path, PathBuf};

use playout_core::host::{OpenDialogOptions, OpenDialogProperty, OpenDialogReturnValue};
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle,
    Win32WindowHandle, WindowHandle,
};
use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName, FOS_ALLOWMULTISELECT,
    FOS_FORCEFILESYSTEM, FOS_FORCESHOWHIDDEN, FOS_PICKFOLDERS, SIGDN_FILESYSPATH,
};

/// A window handle as the crates that take a `HasWindowHandle` want it.
#[derive(Clone, Copy)]
pub struct Win32Parent(pub isize);

impl HasWindowHandle for Win32Parent {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd = NonZeroIsize::new(self.0).ok_or(HandleError::Unavailable)?;
        // SAFETY: the handle is a window of this process; whoever gets it checks that it still exists.
        Ok(unsafe {
            WindowHandle::borrow_raw(RawWindowHandle::Win32(Win32WindowHandle::new(hwnd)))
        })
    }
}

impl HasDisplayHandle for Win32Parent {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::windows())
    }
}

/// Where the dialog opens, and the name in its box: `defaultPath` may be a folder or a file.
fn start_of(path: Option<&Path>) -> (Option<PathBuf>, Option<String>) {
    let Some(path) = path else {
        return (None, None);
    };
    if path.is_dir() {
        return (Some(path.to_path_buf()), None);
    }
    let folder = path.parent().filter(|p| p.is_dir()).map(Path::to_path_buf);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    (folder, name)
}

/// Show the dialog on `owner` (0: on none) and wait for the answer. On a thread of its own: it runs a message loop.
pub async fn open(
    owner: isize,
    options: OpenDialogOptions,
) -> anyhow::Result<OpenDialogReturnValue> {
    let (done, answer) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("file dialog".to_string())
        // A dialog that panics is the caller's error (`done` is dropped).
        .spawn(playout_core::main_process::forward_blocking_panic(
            move || {
                let picked = if options.button_label.is_some() {
                    with_button_label(owner, &options)
                } else {
                    Ok(with_rfd(owner, &options))
                };
                let _ = done.send(picked);
            },
        ))?;
    let file_paths = answer.await??;
    Ok(OpenDialogReturnValue {
        canceled: file_paths.is_empty(),
        file_paths,
    })
}

fn with_rfd(owner: isize, options: &OpenDialogOptions) -> Vec<PathBuf> {
    let mut dialog = rfd::FileDialog::new();
    if owner != 0 {
        dialog = dialog.set_parent(&Win32Parent(owner));
    }
    if let Some(title) = &options.title {
        dialog = dialog.set_title(title);
    }
    let (folder, name) = start_of(options.default_path.as_deref());
    if let Some(folder) = folder {
        dialog = dialog.set_directory(folder);
    }
    if let Some(name) = name {
        dialog = dialog.set_file_name(name);
    }
    let folders = options.has(OpenDialogProperty::OpenDirectory);
    if !folders {
        for filter in &options.filters {
            dialog = dialog.add_filter(&filter.name, &filter.extensions);
        }
    }
    let many = options.has(OpenDialogProperty::MultiSelections);
    match (folders, many) {
        (true, true) => dialog.pick_folders().unwrap_or_default(),
        (true, false) => dialog.pick_folder().into_iter().collect(),
        (false, true) => dialog.pick_files().unwrap_or_default(),
        (false, false) => dialog.pick_file().into_iter().collect(),
    }
}

struct Com;

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: pairs the successful CoInitializeEx of `with_button_label`.
        unsafe { CoUninitialize() };
    }
}

fn with_button_label(owner: isize, options: &OpenDialogOptions) -> anyhow::Result<Vec<PathBuf>> {
    // SAFETY: COM calls on this thread's own apartment; every string outlives the call it is passed to.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let _com = Com;
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        let mut flags = dialog.GetOptions()? | FOS_FORCEFILESYSTEM;
        if options.has(OpenDialogProperty::OpenDirectory) {
            flags |= FOS_PICKFOLDERS;
        }
        if options.has(OpenDialogProperty::MultiSelections) {
            flags |= FOS_ALLOWMULTISELECT;
        }
        if options.has(OpenDialogProperty::ShowHiddenFiles) {
            flags |= FOS_FORCESHOWHIDDEN;
        }
        dialog.SetOptions(flags)?;
        if let Some(title) = &options.title {
            dialog.SetTitle(&HSTRING::from(title.as_str()))?;
        }
        if let Some(label) = &options.button_label {
            dialog.SetOkButtonLabel(&HSTRING::from(label.as_str()))?;
        }
        let (folder, name) = start_of(options.default_path.as_deref());
        if let Some(folder) = folder {
            let item: windows::core::Result<IShellItem> =
                SHCreateItemFromParsingName(&HSTRING::from(folder.as_path()), None);
            if let Ok(item) = item {
                dialog.SetFolder(&item)?;
            }
        }
        if let Some(name) = name {
            dialog.SetFileName(&HSTRING::from(name.as_str()))?;
        }
        let filters: Vec<(HSTRING, HSTRING)> = options
            .filters
            .iter()
            .map(|filter| {
                let globs: Vec<String> =
                    filter.extensions.iter().map(|e| format!("*.{e}")).collect();
                (
                    HSTRING::from(filter.name.as_str()),
                    HSTRING::from(globs.join(";")),
                )
            })
            .collect();
        let specs: Vec<COMDLG_FILTERSPEC> = filters
            .iter()
            .map(|(name, spec)| COMDLG_FILTERSPEC {
                pszName: PCWSTR(name.as_ptr()),
                pszSpec: PCWSTR(spec.as_ptr()),
            })
            .collect();
        if !specs.is_empty() && !options.has(OpenDialogProperty::OpenDirectory) {
            dialog.SetFileTypes(&specs)?;
        }
        let owner = (owner != 0).then_some(HWND(owner as _));
        match dialog.Show(owner) {
            Ok(()) => {}
            Err(err) if err.code() == ERROR_CANCELLED.to_hresult() => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        }
        let results = dialog.GetResults()?;
        let mut picked = Vec::new();
        for index in 0..results.GetCount()? {
            let item: IShellItem = results.GetItemAt(index)?.cast()?;
            let path = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let text = path.to_string();
            CoTaskMemFree(Some(path.0 as _));
            picked.push(PathBuf::from(text?));
        }
        Ok(picked)
    }
}
