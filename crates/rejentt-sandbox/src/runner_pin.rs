use std::{fs::File, io};

/// A descriptor pinned to the one canonical helper beside the host executable.
///
/// This is private to the sandbox crate so callers cannot substitute another executable.
#[derive(Debug)]
#[cfg(target_os = "linux")]
pub(crate) struct SandboxRunnerPin {
    executable: File,
}

#[cfg(target_os = "linux")]
impl SandboxRunnerPin {
    /// Pin the immediate sibling, with bounded fallbacks for known Cargo test layouts.
    pub(crate) fn resolve_sibling() -> io::Result<Self> {
        Self::resolve_for_host(&std::env::current_exe()?)
    }

    fn resolve_for_host(host: &std::path::Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;

        let parent = host
            .parent()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "host executable directory"))?;
        let open_candidate = |directory: &std::path::Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(directory.join("rejentt-sandbox-runner"))
        };
        match open_candidate(parent) {
            Ok(file) => Self::from_open_file(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let directory = Self::cargo_test_directory(host).ok_or(error)?;
                open_candidate(directory).and_then(Self::from_open_file)
            }
            Err(error) => Err(error),
        }
    }

    fn cargo_test_directory(host: &std::path::Path) -> Option<&std::path::Path> {
        use std::ffi::OsStr;

        let parent = host.parent()?;
        if parent.file_name() == Some(OsStr::new("deps")) {
            return parent.parent();
        }
        // Cargo 1.100's default build-dir test layout. Deliberately recognize only
        // this exact package/hash chain; configured separate build dirs fail closed.
        if parent.file_name()? != OsStr::new("out") {
            return None;
        }
        let hash_directory = parent.parent()?;
        let hash = hash_directory.file_name()?.to_str()?;
        if hash.len() != 16
            || !hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        let package = hash_directory.parent()?;
        if package.file_name()? != OsStr::new("rejentt")
            || host.file_name()?.to_str()? != format!("rejentt-{hash}")
        {
            return None;
        }
        let build = package.parent()?;
        if build.file_name()? != OsStr::new("build") {
            return None;
        }
        build.parent()
    }

    pub(crate) fn executable(&self) -> &File {
        &self.executable
    }

    pub(crate) fn from_open_file(file: File) -> io::Result<Self> {
        #[cfg(unix)]
        {
            use std::io::Read;
            use std::os::unix::fs::PermissionsExt;
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sandbox runner sibling is not an executable file",
                ));
            }
            let mut magic = [0u8; 4];
            let mut check = file.try_clone()?;
            check.read_exact(&mut magic)?;
            if magic != *b"\x7fELF" {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "sandbox runner sibling is not an ELF executable",
                ));
            }
            Ok(Self { executable: file })
        }
        #[cfg(not(unix))]
        {
            let _ = file;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "sandbox runner is unavailable on this platform",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        os::unix::fs::{symlink, MetadataExt, PermissionsExt},
        path::{Path, PathBuf},
    };

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("runner-pin-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn host(&self, relative: &str) -> PathBuf {
            let host = self.0.join(relative);
            std::fs::create_dir_all(host.parent().unwrap()).unwrap();
            host
        }
        fn elf(&self, path: &Path) {
            std::fs::write(path, b"\x7fELFfixture").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    const HOST: &str = "debug/build/rejentt/0123456789abcdef/out/rejentt-0123456789abcdef";

    #[test]
    fn cargo_build_layout_opens_and_pins_runner() {
        let fixture = Fixture::new();
        let host = fixture.host(HOST);
        let runner = fixture.0.join("debug/rejentt-sandbox-runner");
        fixture.elf(&runner);
        let pin = SandboxRunnerPin::resolve_for_host(&host).unwrap();
        let inode = pin.executable().metadata().unwrap().ino();
        std::fs::rename(&runner, runner.with_extension("old")).unwrap();
        fixture.elf(&runner);
        assert_eq!(pin.executable().metadata().unwrap().ino(), inode);
        assert_ne!(std::fs::metadata(&runner).unwrap().ino(), inode);
    }

    #[test]
    fn immediate_sibling_wins_and_invalid_sibling_is_terminal() {
        let fixture = Fixture::new();
        let host = fixture.host(HOST);
        let sibling = host.parent().unwrap().join("rejentt-sandbox-runner");
        let fallback = fixture.0.join("debug/rejentt-sandbox-runner");
        fixture.elf(&fallback);
        fixture.elf(&sibling);
        assert_eq!(
            SandboxRunnerPin::resolve_for_host(&host)
                .unwrap()
                .executable()
                .metadata()
                .unwrap()
                .ino(),
            std::fs::metadata(&sibling).unwrap().ino()
        );
        std::fs::write(&sibling, b"not ELF").unwrap();
        assert_eq!(
            SandboxRunnerPin::resolve_for_host(&host)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        std::fs::remove_file(&sibling).unwrap();
        symlink(&fallback, &sibling).unwrap();
        assert!(SandboxRunnerPin::resolve_for_host(&host).is_err());
    }

    #[test]
    fn fallback_rejects_missing_symlink_nonexecutable_and_nonelf() {
        let fixture = Fixture::new();
        let host = fixture.host(HOST);
        let runner = fixture.0.join("debug/rejentt-sandbox-runner");
        assert_eq!(
            SandboxRunnerPin::resolve_for_host(&host)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        let actual = fixture.0.join("actual");
        fixture.elf(&actual);
        symlink(&actual, &runner).unwrap();
        assert!(SandboxRunnerPin::resolve_for_host(&host).is_err());
        std::fs::remove_file(&runner).unwrap();
        fixture.elf(&runner);
        std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            SandboxRunnerPin::resolve_for_host(&host)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&runner, b"not ELF").unwrap();
        assert_eq!(
            SandboxRunnerPin::resolve_for_host(&host)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn only_exact_cargo_layouts_are_recognized() {
        assert_eq!(
            SandboxRunnerPin::cargo_test_directory(Path::new(HOST)),
            Some(Path::new("debug"))
        );
        assert_eq!(
            SandboxRunnerPin::cargo_test_directory(Path::new("debug/deps/rejentt-abc")),
            Some(Path::new("debug"))
        );
        for host in [
            "debug/build/rejentt/0123456789abcdeF/out/rejentt-0123456789abcdeF",
            "debug/build/rejentt/0123456789abcdef/out/rejentt-fedcba9876543210",
            "debug/build/other/0123456789abcdef/out/rejentt-0123456789abcdef",
            "debug/other/rejentt/0123456789abcdef/out/rejentt-0123456789abcdef",
            "debug/build/rejentt/123/out/rejentt-123",
            "debug/build/rejentt/0123456789abcdef/else/rejentt-0123456789abcdef",
        ] {
            assert_eq!(
                SandboxRunnerPin::cargo_test_directory(Path::new(host)),
                None,
                "{host}"
            );
        }
    }
}
