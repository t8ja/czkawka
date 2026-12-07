use std::path::{MAIN_SEPARATOR, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crossbeam_channel::Sender;
use czkawka_core::common::ffmpeg_utils::is_ffmpeg_available;
use czkawka_core::common::progress_data::ProgressData;
#[cfg(not(test))]
use czkawka_core::tools::broken_files::repair_single_broken_file;
use czkawka_core::tools::broken_files::{CheckedTypes, ReferenceTwinIndex};
use slint::{ComponentHandle, Model, Weak};

use crate::model_operations::model_processor::{MessageType, ModelProcessor, ProcessFunction};
use crate::simpler_model::{SimplerSingleMainListModel, ToSimplerVec};
use crate::{Callabler, GuiState, MainWindow, Settings};

pub(crate) fn connect_repair_broken(app: &MainWindow, progress_sender: Sender<ProgressData>, stop_flag: Arc<AtomicBool>) {
    let a = app.as_weak();
    app.global::<Callabler>().on_repair_broken_items(move || {
        let weak_app = a.clone();
        let progress_sender = progress_sender.clone();
        let stop_flag = stop_flag.clone();
        stop_flag.store(false, Ordering::Relaxed);
        let app = a.upgrade().expect("Failed to upgrade app :(");
        let active_tab = app.global::<GuiState>().get_active_tab();

        let included_model = app.global::<Settings>().get_included_paths_model();
        let mut scan_roots = Vec::new();
        let mut reference_dirs = Vec::new();
        for idx in 0..included_model.row_count() {
            if let Some(item) = included_model.row_data(idx) {
                let p = PathBuf::from(item.path.as_str());
                if p.is_dir() {
                    if item.referenced_path {
                        reference_dirs.push(p.clone());
                    }
                    scan_roots.push(p);
                }
            }
        }
        // When multiple directories are scanned without an explicit reference flag, allow verified
        // healthy twins from sibling directories (the broken file itself is excluded and any twin
        // must pass deep integrity verification + BLAKE3 copy verification).
        if reference_dirs.is_empty() && scan_roots.len() >= 2 {
            reference_dirs.clone_from(&scan_roots);
        }

        let processor = ModelProcessor::new(active_tab);
        processor.repair_broken_selected_files(progress_sender, weak_app, stop_flag, scan_roots, reference_dirs);
    });
}

impl ModelProcessor {
    fn repair_broken_selected_files(
        self,
        progress_sender: Sender<ProgressData>,
        weak_app: Weak<MainWindow>,
        stop_flag: Arc<AtomicBool>,
        scan_roots: Vec<PathBuf>,
        reference_dirs: Vec<PathBuf>,
    ) {
        let model = self.active_tab.get_tool_model(&weak_app.upgrade().expect("Failed to upgrade app :("));
        let simpler_model = model.to_simpler_enumerated_vec();
        thread::spawn(move || {
            let path_idx = self.active_tab.get_str_path_idx();
            let name_idx = self.active_tab.get_str_name_idx();

            let twin_index = (!reference_dirs.is_empty()).then(|| ReferenceTwinIndex::build(&reference_dirs));
            let mut checked_types = CheckedTypes::AUDIO | CheckedTypes::IMAGE | CheckedTypes::ARCHIVE | CheckedTypes::PDF | CheckedTypes::FONT | CheckedTypes::MARKUP;
            if is_ffmpeg_available() {
                checked_types |= CheckedTypes::VIDEO_FFPROBE;
            }
            let repair_stop_flag = Arc::clone(&stop_flag);

            let repair_fnc = move |data: &SimplerSingleMainListModel| {
                let full_path = format!("{}{MAIN_SEPARATOR}{}", data.val_str[path_idx], data.val_str[name_idx]);
                repair_broken_single_file(&full_path, &scan_roots, twin_index.as_ref(), checked_types, &repair_stop_flag)
            };

            self.process_and_update_gui_state(
                &weak_app,
                stop_flag,
                &progress_sender,
                simpler_model,
                &ProcessFunction::Simple(Box::new(repair_fnc)),
                MessageType::RepairBroken,
                false,
            );
        });
    }
}

#[cfg(not(test))]
fn repair_broken_single_file(
    file_path: &str,
    scan_roots: &[PathBuf],
    twin_index: Option<&ReferenceTwinIndex>,
    checked_types: CheckedTypes,
    stop_flag: &Arc<AtomicBool>,
) -> Result<(), String> {
    repair_single_broken_file(PathBuf::from(file_path).as_path(), scan_roots, twin_index, checked_types, true, true, false, stop_flag)
        .map(|_| ())
        .map_err(|e| format!("Failed to repair \"{file_path}\": {e}"))
}

#[cfg(test)]
fn repair_broken_single_file(
    full_path: &str,
    _scan_roots: &[PathBuf],
    _twin_index: Option<&ReferenceTwinIndex>,
    _checked_types: CheckedTypes,
    _stop_flag: &Arc<AtomicBool>,
) -> Result<(), String> {
    if full_path.contains("test_error") {
        return Err(format!("Test error for item: {full_path}"));
    }
    Ok(())
}
