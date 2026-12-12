use super::*;
use std::fs as host_fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;

struct Fixture {
    root: PathBuf,
    lower: PathBuf,
    upper: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("rejentt-copy-{}", uuid::Uuid::new_v4()));
        let lower = root.join("lower");
        let upper = root.join("upper");
        host_fs::create_dir_all(&lower).unwrap();
        host_fs::create_dir_all(&upper).unwrap();
        Self { root, lower, upper }
    }

    fn copy(&self, cwd: &str, limits: Limits) -> io::Result<File> {
        copy_workspace(
            &File::open(&self.lower).unwrap(),
            &File::open(&self.upper).unwrap(),
            cwd,
            limits,
        )
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = host_fs::remove_dir_all(&self.root);
    }
}

#[test]
fn bounded_copy_rejects_a_destination_that_is_not_tmpfs() {
    let f = Fixture::new();
    let lower = File::open(&f.lower).unwrap();
    let workspace = File::open("/proc/self").unwrap();

    let error = copy_bounded_workspace(&lower, &workspace, ".").unwrap_err();

    assert!(error
        .to_string()
        .contains("destination is not a workspace tmpfs"));
}

#[test]
fn copies_independent_files_and_preserves_link_entries_without_following() {
    let f = Fixture::new();
    host_fs::create_dir(f.lower.join("nested")).unwrap();
    let source = f.lower.join("nested/code");
    host_fs::write(&source, b"first").unwrap();
    host_fs::set_permissions(&source, host_fs::Permissions::from_mode(0o4755)).unwrap();
    host_fs::hard_link(&source, f.lower.join("second")).unwrap();
    symlink("../missing", f.lower.join("nested/link")).unwrap();

    let cwd = f.copy("nested", PROFILE_LIMITS).unwrap();
    let pinned_path = format!("/proc/self/fd/{}/code", cwd.as_raw_fd());
    assert_eq!(host_fs::read(&pinned_path).unwrap(), b"first");
    assert_eq!(
        host_fs::read_link(f.upper.join("nested/link")).unwrap(),
        PathBuf::from("../missing")
    );
    assert!(!f.upper.join("missing").exists());
    let mode = host_fs::metadata(&pinned_path)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o711);
    host_fs::write(pinned_path, b"changed").unwrap();
    assert_eq!(host_fs::read(&source).unwrap(), b"first");
    assert_eq!(host_fs::read(f.upper.join("second")).unwrap(), b"first");
}

#[test]
fn rejects_working_directory_links_and_special_entries() {
    let f = Fixture::new();
    host_fs::create_dir(f.lower.join("nested")).unwrap();
    symlink("nested", f.lower.join("alias")).unwrap();
    assert!(f.copy("alias", PROFILE_LIMITS).is_err());

    let f = Fixture::new();
    let src = File::open(&f.lower).unwrap();
    fs::mkfifoat(&src, c"pipe", Mode::from_raw_mode(0o600)).unwrap();
    let error = f.copy(".", PROFILE_LIMITS).unwrap_err();
    assert!(error.to_string().contains("rejects special files"));
    assert!(!f.upper.join("pipe").exists());
}

#[test]
fn enforces_file_total_entry_and_depth_limits() {
    let cases = [
        (
            Limits {
                file_bytes: 2,
                ..PROFILE_LIMITS
            },
            "file exceeds",
        ),
        (
            Limits {
                total_bytes: 4,
                ..PROFILE_LIMITS
            },
            "byte limit",
        ),
        (
            Limits {
                entries: 2,
                ..PROFILE_LIMITS
            },
            "entry limit",
        ),
        (
            Limits {
                depth: 1,
                ..PROFILE_LIMITS
            },
            "depth limit",
        ),
    ];
    for (limits, expected) in cases {
        let f = Fixture::new();
        host_fs::create_dir(f.lower.join("inner")).unwrap();
        host_fs::write(f.lower.join("a"), b"one").unwrap();
        host_fs::write(f.lower.join("inner/b"), b"two").unwrap();
        let error = f.copy(".", limits).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn final_verification_rejects_file_changes_and_replaced_entries() {
    for replace in [false, true] {
        let f = Fixture::new();
        host_fs::create_dir(f.lower.join("nested")).unwrap();
        let source = f.lower.join("nested/file");
        host_fs::write(&source, b"initial").unwrap();
        let lower = File::open(&f.lower).unwrap();
        let upper = File::open(&f.upper).unwrap();
        let mut budget = Budget {
            limits: PROFILE_LIMITS,
            entries: 0,
            bytes: 0,
        };
        let manifest =
            copy_directory(&lower, &upper, stat(&lower).unwrap(), 0, &mut budget).unwrap();
        verify_directory(&lower, &manifest).unwrap();
        if replace {
            host_fs::rename(&source, f.lower.join("nested/replaced")).unwrap();
            symlink("replaced", &source).unwrap();
        } else {
            host_fs::write(&source, b"edited after copy").unwrap();
        }
        assert!(verify_directory(&lower, &manifest).is_err());
    }
}

#[test]
fn pinned_workspace_stamp_rejects_a_different_mount_even_on_the_same_device() {
    let f = Fixture::new();
    let root = File::open(&f.lower).unwrap();
    let expected = stat(&root).unwrap();
    let mut other_mount = expected;
    other_mount.1 ^= 1;
    assert!(other_mount.check_same_mount(&expected).is_err());
    assert!(expected.check(other_mount).is_err());
    assert!(stat(&root).unwrap().check_same_mount(&expected).is_ok());
}

#[test]
fn rejects_a_nonempty_destination_without_overwriting() {
    let f = Fixture::new();
    host_fs::write(f.lower.join("a"), b"source").unwrap();
    host_fs::write(f.upper.join("a"), b"destination").unwrap();
    assert!(f.copy(".", PROFILE_LIMITS).is_err());
    assert_eq!(host_fs::read(f.upper.join("a")).unwrap(), b"destination");
}
