use super::*;

/// Extraction is owned by the drag data object. Merely advertising CF_HDROP or
/// cancelling the drag before any target requests the files does no archive I/O.
pub(crate) struct DragExport {
    file: PathBuf,
    selected: Vec<PathBuf>,
    prepared: OnceLock<Result<ExtractedFiles, String>>,
}

impl DragExport {
    pub(crate) fn new(file: PathBuf, selected: Vec<PathBuf>) -> Self {
        Self {
            file,
            selected,
            prepared: OnceLock::new(),
        }
    }

    pub(crate) fn paths(&self) -> Result<&[PathBuf], String> {
        self.prepared
            .get_or_init(|| {
                if self.selected.is_empty() {
                    return Err("请选择要拖出的压缩包项目".into());
                }
                extract_scoped(&self.file, &self.selected)
            })
            .as_ref()
            .map(|files| files.paths.as_slice())
            .map_err(Clone::clone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_an_unrequested_export_never_opens_the_archive() {
        let temp = Scratch::new(&std::env::temp_dir()).unwrap();
        let missing = temp.0.join("unopened.zip");
        let export = DragExport::new(missing.clone(), vec![missing.join("file.txt")]);
        assert!(export.prepared.get().is_none());
        drop(export);
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 0);
    }

    #[test]
    #[ignore = "requires installed 7-Zip"]
    fn drag_shares_selected_files_until_the_last_consumer_releases_them() {
        let temp = Scratch::new(&std::env::temp_dir()).unwrap();
        let archive = temp.0.join("drag.zip");
        let seed = temp.0.join("seed");
        fs::create_dir_all(seed.join("folder/empty")).unwrap();
        fs::write(seed.join("folder/nested.txt"), b"nested").unwrap();
        fs::write(seed.join("second.txt"), b"second").unwrap();
        fs::write(seed.join("nested.txt"), b"other folder").unwrap();
        fs::write(seed.join("unselected.txt"), b"unselected").unwrap();
        run(seven("a")
            .unwrap()
            .current_dir(&seed)
            .arg("--")
            .arg(&archive)
            .args(["folder", "second.txt", "unselected.txt", "nested.txt"]))
        .unwrap();
        let original = fs::read(&archive).unwrap();

        let export = Arc::new(DragExport::new(
            archive.clone(),
            vec![
                archive.join("folder"),
                archive.join("folder/nested.txt"),
                archive.join("second.txt"),
            ],
        ));
        let consumer = export.clone();
        let paths = export.paths().unwrap().to_vec();
        assert_eq!(paths.len(), 2);
        let root = paths[0].parent().unwrap().to_owned();
        assert_eq!(paths, [root.join("folder"), root.join("second.txt")]);
        assert_eq!(consumer.paths().unwrap(), paths);
        drop(export);
        assert_eq!(fs::read(paths[0].join("nested.txt")).unwrap(), b"nested");
        assert!(paths[0].join("empty").is_dir());
        assert_eq!(fs::read(&paths[1]).unwrap(), b"second");
        assert!(!root.join("unselected.txt").exists());
        drop(consumer);
        assert!(!root.exists());

        let matching_names = DragExport::new(
            archive.clone(),
            vec![archive.join("nested.txt"), archive.join("folder/nested.txt")],
        );
        let paths = matching_names.paths().unwrap();
        assert_ne!(paths[0], paths[1]);
        assert_eq!(paths[0].file_name(), paths[1].file_name());
        assert_eq!(fs::read(&paths[0]).unwrap(), b"other folder");
        assert_eq!(fs::read(&paths[1]).unwrap(), b"nested");
        drop(matching_names);
        assert_eq!(fs::read(archive).unwrap(), original);
    }
}
