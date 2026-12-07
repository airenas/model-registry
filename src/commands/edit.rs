use super::{BUCKET_REQUIRED, CmdResult, Command, StorageFactory, open_storage, s3_factory};
use crate::models::consts::MODELS_LOCK;
use crate::models::index::models_key;
use crate::models::lock_key;
use crate::models::versions::versions_key;
use crate::storage::Storage;
use crate::storage::lock::with_lock;
use clap::{Arg, ArgMatches, Command as ClapCommand};
use std::io::Write;
use std::path::Path;

pub struct Edit {
    factory: StorageFactory,
}

impl Edit {
    pub fn new() -> Self {
        Self::with_factory(s3_factory())
    }

    pub fn with_factory(factory: StorageFactory) -> Self {
        Self { factory }
    }

    fn run_with_editor(
        &self,
        args: &ArgMatches,
        out: &mut dyn Write,
        editor: impl FnOnce(&Path) -> CmdResult,
    ) -> CmdResult {
        let bucket = args.get_one::<String>("bucket").ok_or(BUCKET_REQUIRED)?;
        let (key, lock) = match args.get_one::<String>("model") {
            Some(model) => {
                let model = super::grouped(args, model);
                (versions_key(&model)?, lock_key(&model)?)
            }
            None => (models_key().to_string(), MODELS_LOCK.to_string()),
        };
        let storage = open_storage(&self.factory, args)?;
        let changed = with_lock(storage.as_ref(), &lock, || {
            edit_file(storage.as_ref(), &key, editor)
        })?;
        if changed {
            writeln!(out, "Updated s3://{bucket}/{key}")?;
        } else {
            writeln!(out, "No changes to s3://{bucket}/{key}")?;
        }
        Ok(())
    }
}

impl Default for Edit {
    fn default() -> Self {
        Self::new()
    }
}

impl Command for Edit {
    fn definition(&self) -> ClapCommand {
        ClapCommand::new("edit")
            .about("Manually edit registry metadata in Vim")
            .arg(
                Arg::new("model").help(
                    "Model whose versions.json to edit; omit to edit the bucket's models.json",
                ),
            )
    }

    fn run(&self, args: &ArgMatches, out: &mut dyn Write) -> CmdResult {
        self.run_with_editor(args, out, |path| {
            let status = std::process::Command::new("vim").arg(path).status()?;
            if !status.success() {
                return Err(format!("vim exited with {status}").into());
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::parse_for_test;
    use crate::storage::mem::MemStorage;
    use crate::storage::{OnBytes, StorageResult};

    fn cmd(mem: &MemStorage) -> Edit {
        let mem = mem.clone();
        Edit::with_factory(Box::new(move |_| Ok(Box::new(mem.clone()))))
    }

    #[test]
    fn edits_correct_file_under_its_lock() {
        let mem = MemStorage::default();
        mem.put("models.json", b"broken index").unwrap();
        mem.put("group/model/versions.json", b"broken versions")
            .unwrap();
        let command = cmd(&mem);
        for (args, key, lock) in [
            (
                vec!["edit", "-b", "bucket", "-g", "group"],
                "models.json",
                ".models.lock",
            ),
            (
                vec!["edit", "model", "-b", "bucket", "-g", "group"],
                "group/model/versions.json",
                "group/model/.lock",
            ),
        ] {
            let matches = parse_for_test(command.definition(), &args).unwrap();
            let mut out = Vec::new();
            command
                .run_with_editor(&matches, &mut out, |path| {
                    assert!(mem.exists(lock)?);
                    assert_eq!(std::fs::read(path)?, mem.get(key)?);
                    std::fs::write(path, b"repaired")?;
                    Ok(())
                })
                .unwrap();
            assert_eq!(mem.get(key).unwrap(), b"repaired");
            assert!(!mem.exists(lock).unwrap());
            assert!(
                String::from_utf8(out)
                    .unwrap()
                    .contains(&format!("s3://bucket/{key}"))
            );
        }
    }

    #[test]
    fn unchanged_and_missing_files_are_not_uploaded() {
        let mem = MemStorage::default();
        mem.put("models.json", b"original").unwrap();
        assert!(!edit_file(&mem, "models.json", |_| Ok(())).unwrap());
        assert!(!edit_file(&FailingUpload, "models.json", |_| Ok(())).unwrap());
        assert_eq!(mem.get("models.json").unwrap(), b"original");
        assert!(edit_file(&mem, "missing", |_| panic!("editor must not start")).is_err());
    }

    #[test]
    fn refuses_to_edit_a_locked_file() {
        let mem = MemStorage::default();
        mem.put("models.json", b"original").unwrap();
        let command = cmd(&mem);
        let matches = parse_for_test(command.definition(), &["edit", "-b", "bucket"]).unwrap();
        with_lock(&mem, MODELS_LOCK, || {
            let err = command
                .run_with_editor(&matches, &mut Vec::new(), |_| {
                    panic!("editor must not start while locked")
                })
                .unwrap_err();
            assert!(err.to_string().contains("locked by"));
            Ok(())
        })
        .unwrap();
        assert_eq!(mem.get("models.json").unwrap(), b"original");
    }

    #[test]
    fn editor_error_preserves_changes_without_uploading() {
        let mem = MemStorage::default();
        mem.put("models.json", b"original").unwrap();
        let mut path = None;
        let error = edit_file(&mem, "models.json", |p| {
            path = Some(p.to_path_buf());
            std::fs::write(p, b"edited")?;
            Err("editor failed".into())
        })
        .unwrap_err()
        .to_string();
        let path = path.unwrap();
        assert!(error.contains("editor failed"));
        assert!(error.contains(path.to_str().unwrap()));
        assert_eq!(std::fs::read(&path).unwrap(), b"edited");
        assert_eq!(mem.get("models.json").unwrap(), b"original");
        std::fs::remove_file(path).unwrap();
    }

    struct FailingUpload;

    impl Storage for FailingUpload {
        fn put(&self, _: &str, _: &[u8]) -> StorageResult<()> {
            Err("upload failed".into())
        }
        fn get(&self, _: &str) -> StorageResult<Vec<u8>> {
            Ok(b"original".to_vec())
        }
        fn put_file(&self, _: &str, _: &Path, _: OnBytes) -> StorageResult<()> {
            unreachable!()
        }
        fn get_file(&self, _: &str, _: &Path, _: OnBytes) -> StorageResult<()> {
            unreachable!()
        }
        fn exists(&self, _: &str) -> StorageResult<bool> {
            unreachable!()
        }
        fn list(&self, _: &str) -> StorageResult<Vec<String>> {
            unreachable!()
        }
        fn delete_prefix(&self, _: &str) -> StorageResult<usize> {
            unreachable!()
        }
    }

    #[test]
    fn upload_error_preserves_local_changes() {
        let mut path = None;
        let error = edit_file(&FailingUpload, "models.json", |p| {
            path = Some(p.to_path_buf());
            std::fs::write(p, b"edited")?;
            Ok(())
        })
        .unwrap_err()
        .to_string();
        let path = path.unwrap();
        assert!(error.contains("upload failed"));
        assert!(error.contains(path.to_str().unwrap()));
        assert_eq!(std::fs::read(&path).unwrap(), b"edited");
        std::fs::remove_file(path).unwrap();
    }
}

fn edit_file(
    storage: &dyn Storage,
    key: &str,
    editor: impl FnOnce(&Path) -> CmdResult,
) -> Result<bool, Box<dyn std::error::Error>> {
    let original = storage.get(key)?;
    let mut file = tempfile::Builder::new().suffix(".json").tempfile()?;
    file.write_all(&original)?;
    file.flush()?;

    let result: Result<bool, Box<dyn std::error::Error>> = (|| {
        editor(file.path())?;
        let edited = std::fs::read(file.path())?;
        if edited == original {
            return Ok(false);
        }
        storage.put(key, &edited)?;
        Ok(true)
    })();

    match result {
        Ok(changed) => Ok(changed),
        Err(error) => match file.keep() {
            Ok((_, path)) => {
                Err(format!("{error}; local copy retained at {}", path.display()).into())
            }
            Err(keep_error) => {
                Err(format!("{error}; failed to retain local copy: {keep_error}").into())
            }
        },
    }
}
