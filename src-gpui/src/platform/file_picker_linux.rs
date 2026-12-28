//! Save/open dialogs for CSV and configuration transfers, outside Windows.
//! The dialog runs on its own thread, as on Windows, so the window keeps
//! drawing; the desktop's portal or toolkit dialog places itself.
use gpui_kit::Window;
use std::path::PathBuf;

pub(crate) fn start(
    _window: &Window,
    _elevated: bool,
    _pinned: bool,
    dialog: rfd::FileDialog,
    save: bool,
) -> std::io::Result<smol::channel::Receiver<Option<PathBuf>>> {
    let (tx, rx) = smol::channel::bounded(1);
    std::thread::Builder::new()
        .name("argus-file-picker".into())
        .spawn(move || {
            let path = if save {
                dialog.save_file()
            } else {
                dialog.pick_file()
            };
            let _ = tx.send_blocking(path);
        })?;
    Ok(rx)
}
