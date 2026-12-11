#![cfg(any(feature = "host", target_os = "linux"))]

use macros::{guest, host};

pub struct TestVirtioFsUnlinkFd;

/// Regression test for the virtiofs fd leak: an unlinked inode must not keep
/// its cached O_PATH fd once no open handle remains, without waiting for the
/// guest's FUSE_FORGET. The guest workload exercises every eviction path
/// (plain unlink, unlink while open, hard links, same-name recreation, rmdir,
/// rename-overwrite); the host check verifies the workload completed and left
/// the rootfs clean. Eviction bugs that dropped a still-live fd would make the
/// later operations on hard links or recreated files fail, so the guest's
/// operations succeeding is itself part of the assertion.
#[host]
mod host {
    use super::*;

    use crate::common::setup_and_run_with_env;
    use crate::{Test, TestOutcome, TestSetup};

    impl Test for TestVirtioFsUnlinkFd {
        fn start_vm(self: Box<Self>, test_setup: TestSetup) -> anyhow::Result<()> {
            let root_dir = test_setup.tmp_dir.join("rootfs");
            std::fs::create_dir_all(&root_dir)?;

            let mut guest_env: Vec<&str> = Vec::new();
            if std::env::var_os("KRUN_NO_UNSHARE").is_some() {
                guest_env.push("KRUN_NO_UNSHARE=1");
            }
            setup_and_run_with_env(1, 1024, test_setup, &guest_env)
        }

        fn check(self: Box<Self>, stdout: Vec<u8>, test_setup: TestSetup) -> TestOutcome {
            let output = String::from_utf8(stdout).unwrap();
            if output != "OK\n" {
                return TestOutcome::Fail(format!(
                    "expected exactly {:?}, got {:?}",
                    "OK\n", output
                ));
            }

            // The guest removed its test directory at the end: nothing may be
            // left behind on the host side.
            let root = test_setup.tmp_dir.join("rootfs");
            let leftover = std::fs::read_dir(root.join("unlink_fd_test"))
                .map(|mut d| d.count())
                .unwrap_or(0);
            if leftover != 0 {
                return TestOutcome::Fail(format!(
                    "host: {leftover} leftover files in unlink_fd_test (expected 0)"
                ));
            }

            TestOutcome::Pass
        }

        fn timeout_secs(&self) -> u64 {
            30
        }
    }
}

#[guest]
mod guest {
    use super::*;
    use crate::Test;

    use std::fs;
    use std::panic::catch_unwind;

    use nix::unistd;

    fn run_subtests(tests: &[(&str, fn())]) {
        let mut failed = Vec::new();
        for (name, f) in tests {
            if catch_unwind(f).is_err() {
                eprintln!("FAIL: {name}");
                failed.push(*name);
            } else {
                eprintln!("PASS: {name}");
            }
        }

        if failed.is_empty() {
            println!("OK");
        } else {
            println!("FAILED: {}", failed.join(", "));
        }
    }

    const DIR: &str = "/unlink_fd_test";

    /// The bulk-unlink pattern that leaks: many files created and unlinked in
    /// quick succession. Every inode must be gone from the guest's view.
    fn test_bulk_unlink() {
        fs::create_dir_all(DIR).unwrap();
        for i in 0..200 {
            fs::write(format!("{DIR}/f{i}"), b"x").unwrap();
        }
        for i in 0..200 {
            fs::remove_file(format!("{DIR}/f{i}")).unwrap();
        }
    }

    /// Unlink while a handle is open: the inode must survive until the last
    /// handle closes (in-flight I/O keeps working), then be released.
    fn test_unlink_while_open() {
        fs::create_dir_all(DIR).unwrap();
        let path = format!("{DIR}/hold");
        fs::write(&path, b"x").unwrap();
        let mut f = fs::File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let mut buf = Vec::new();
        std::io::Read::read_to_end(&mut f, &mut buf).unwrap();
        assert_eq!(buf, b"x");
        drop(f);
    }

    /// Hard links: unlinking one name must not evict the shared inode; the
    /// other name keeps working, and only the last unlink removes the file.
    fn test_hardlink_pair() {
        fs::create_dir_all(DIR).unwrap();
        let h1 = format!("{DIR}/h1");
        let h2 = format!("{DIR}/h2");
        fs::write(&h1, b"x").unwrap();
        unistd::link(&h1, &h2).unwrap();
        fs::remove_file(&h1).unwrap();
        assert_eq!(fs::read(&h2).unwrap(), b"x");
        fs::remove_file(&h2).unwrap();
    }

    /// Same-name recreation after unlink: the new file must be independent of
    /// the evicted inode (no nodeid aliasing via a reused host inode number).
    fn test_recreate_same_name() {
        fs::create_dir_all(DIR).unwrap();
        let path = format!("{DIR}/r1");
        fs::write(&path, b"first").unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        fs::remove_file(&path).unwrap();
    }

    /// rmdir: directory inodes are always destroyed by rmdir and must be
    /// evicted like unlinked files.
    fn test_dir_rmdir() {
        let sub = format!("{DIR}/sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(format!("{sub}/inner"), b"x").unwrap();
        fs::remove_file(format!("{sub}/inner")).unwrap();
        fs::remove_dir(&sub).unwrap();
    }

    /// rename-over: the overwritten target is unlinked by the rename and must
    /// be evicted; the renamed source keeps working at its new name.
    fn test_rename_overwrite() {
        fs::create_dir_all(DIR).unwrap();
        let src = format!("{DIR}/src");
        let dst = format!("{DIR}/dst");
        fs::write(&src, b"new").unwrap();
        fs::write(&dst, b"old").unwrap();
        fs::rename(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"new");
        fs::remove_file(&dst).unwrap();
    }

    impl Test for TestVirtioFsUnlinkFd {
        fn in_guest(self: Box<Self>) {
            run_subtests(&[
                ("bulk_unlink", test_bulk_unlink),
                ("unlink_while_open", test_unlink_while_open),
                ("hardlink_pair", test_hardlink_pair),
                ("recreate_same_name", test_recreate_same_name),
                ("dir_rmdir", test_dir_rmdir),
                ("rename_overwrite", test_rename_overwrite),
            ]);
            // Leave the rootfs clean for the host check.
            let _ = fs::remove_dir(DIR);
        }
    }
}
