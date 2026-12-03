use crate::task_lifecycle::MAX_TASK_SESSION_CHECKPOINT_BYTES;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

pub(super) fn read_task_checkpoint(path: &Path) -> io::Result<Vec<u8>> {
    read_checkpoint_bytes(File::open(path)?)
}

pub(super) fn read_regular_task_checkpoint(path: &Path) -> io::Result<Vec<u8>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "checkpoint must be a regular file",
        ));
    }
    read_checkpoint_bytes(file)
}

fn read_checkpoint_bytes(file: File) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(MAX_TASK_SESSION_CHECKPOINT_BYTES + 1);
    file.take((MAX_TASK_SESSION_CHECKPOINT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_TASK_SESSION_CHECKPOINT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("checkpoint exceeds {MAX_TASK_SESSION_CHECKPOINT_BYTES} bytes"),
        ));
    }
    Ok(bytes)
}

pub(super) fn validate_checkpoint_output_path(path: &Path) -> io::Result<()> {
    if path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "checkpoint output must name a new file",
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "checkpoint output already exists",
            ));
        }
        Err(cause) if cause.kind() == io::ErrorKind::NotFound => {}
        Err(cause) => return Err(cause),
    }
    let parent = checkpoint_parent(path);
    if !fs::metadata(parent)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "checkpoint output parent is not a directory",
        ));
    }
    Ok(())
}

pub(super) fn write_task_checkpoint(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_TASK_SESSION_CHECKPOINT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("checkpoint exceeds {MAX_TASK_SESSION_CHECKPOINT_BYTES} bytes"),
        ));
    }
    write_new_checkpoint(path, |file| file.write_all(bytes))
}

fn checkpoint_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn write_new_checkpoint(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    // Stage in the destination directory for same-filesystem publication.
    // A failed write never exposes a partial checkpoint at the requested path.
    let mut temporary = tempfile::Builder::new()
        .prefix(".krypper-checkpoint-")
        .tempfile_in(checkpoint_parent(path))?;
    write(temporary.as_file_mut())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist_noclobber(path)
        .map_err(|failure| failure.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        read_task_checkpoint, validate_checkpoint_output_path, write_new_checkpoint,
        write_task_checkpoint,
    };
    use crate::task_lifecycle::MAX_TASK_SESSION_CHECKPOINT_BYTES;
    use crate::test_support::TempDir;
    use std::fs;
    use std::io::{self, Write};
    use std::path::Path;

    struct FixtureDirectory(TempDir);

    impl FixtureDirectory {
        fn new() -> Self {
            Self(TempDir::with_prefix("krypper-checkpoint-files-"))
        }

        fn path(&self) -> &Path {
            self.0.path()
        }
    }

    #[test]
    fn reads_checkpoint_up_to_the_size_limit() {
        let fixture = FixtureDirectory::new();
        let path = fixture.path().join("checkpoint.json");
        let expected = vec![b'x'; MAX_TASK_SESSION_CHECKPOINT_BYTES];
        fs::write(&path, &expected).expect("write checkpoint fixture");

        assert_eq!(
            read_task_checkpoint(&path).expect("read checkpoint"),
            expected
        );
    }

    #[test]
    fn rejects_checkpoint_larger_than_the_size_limit() {
        let fixture = FixtureDirectory::new();
        let path = fixture.path().join("checkpoint.json");
        fs::write(&path, vec![b'x'; MAX_TASK_SESSION_CHECKPOINT_BYTES + 1])
            .expect("write oversized checkpoint fixture");

        let error = read_task_checkpoint(&path).expect_err("oversized checkpoint must fail");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            format!("checkpoint exceeds {MAX_TASK_SESSION_CHECKPOINT_BYTES} bytes")
        );
    }

    #[test]
    fn validates_output_path_name_parent_and_existing_file() {
        let fixture = FixtureDirectory::new();
        let no_name = validate_checkpoint_output_path(Path::new("/"))
            .expect_err("root path must not be an output file");
        assert_eq!(no_name.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            no_name.to_string(),
            "checkpoint output must name a new file"
        );

        let valid = fixture.path().join("new checkpoint.json");
        validate_checkpoint_output_path(&valid).expect("new file in existing directory");

        let parent_file = fixture.path().join("parent-file");
        fs::write(&parent_file, b"file").expect("write parent fixture");
        let invalid_parent_path = parent_file.join("checkpoint.json");
        let expected_parent_error = fs::symlink_metadata(&invalid_parent_path)
            .expect_err("a regular file cannot contain a checkpoint file");
        let invalid_parent = validate_checkpoint_output_path(&invalid_parent_path)
            .expect_err("output parent must be a directory");
        assert_eq!(invalid_parent.kind(), expected_parent_error.kind());
        assert_eq!(
            invalid_parent.to_string(),
            expected_parent_error.to_string()
        );

        fs::write(&valid, b"existing").expect("create existing checkpoint fixture");
        let existing = validate_checkpoint_output_path(&valid)
            .expect_err("existing output path must be rejected");
        assert_eq!(existing.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(existing.to_string(), "checkpoint output already exists");
    }

    #[test]
    fn writes_checkpoint_with_create_new_semantics() {
        let fixture = FixtureDirectory::new();
        let path = fixture.path().join("checkpoint.json");
        write_task_checkpoint(&path, b"first checkpoint").expect("write new checkpoint");

        let collision = write_task_checkpoint(&path, b"replacement")
            .expect_err("checkpoint writes must not overwrite");
        assert_eq!(collision.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            fs::read(&path).expect("read existing checkpoint"),
            b"first checkpoint"
        );
    }

    #[test]
    fn failed_checkpoint_write_leaves_no_final_or_staging_file() {
        let fixture = FixtureDirectory::new();
        let path = fixture.path().join("checkpoint.json");
        let error = write_new_checkpoint(&path, |file| {
            file.write_all(b"partial checkpoint")?;
            assert!(!path.exists());
            Err(io::Error::other("injected checkpoint write failure"))
        })
        .expect_err("partial write must fail");
        assert_eq!(error.to_string(), "injected checkpoint write failure");
        assert!(!path.exists());
        assert_eq!(fs::read_dir(fixture.path()).unwrap().count(), 0);

        write_task_checkpoint(&path, b"successful retry").expect("retry at the original path");
        assert_eq!(read_task_checkpoint(&path).unwrap(), b"successful retry");
    }

    #[test]
    fn rejects_oversized_checkpoint_before_creating_output() {
        let fixture = FixtureDirectory::new();
        let path = fixture.path().join("checkpoint.json");
        let error =
            write_task_checkpoint(&path, &vec![b'x'; MAX_TASK_SESSION_CHECKPOINT_BYTES + 1])
                .expect_err("oversized checkpoint must fail");

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            error.to_string(),
            format!("checkpoint exceeds {MAX_TASK_SESSION_CHECKPOINT_BYTES} bytes")
        );
        assert!(!path.exists());
    }
}
