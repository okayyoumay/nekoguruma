//! Walker tests on real files. The per-entry rules are tested next to the rules themselves.

use std::{fs, path::Path};

use super::*;

/// The roles and reasons of the findings, for compact assertions. Only the Unix tests use it.
#[cfg(unix)]
fn found(r: &Result<(), WritabilityError>) -> Vec<(Role, &Reason)> {
    match r {
        Ok(()) => Vec::new(),
        Err(e) => e.findings.iter().map(|f| (f.role, &f.reason)).collect(),
    }
}

fn strictly_find(e: &WritabilityError, path: &Path, role: Role) -> bool {
    e.findings.iter().any(|f| f.path == path && f.role == role)
}

#[test]
fn relative_paths_are_not_absolute() {
    let policy = Policy::system().trusting_current_user();
    let r = check_writability_with(Path::new("lib.so"), &[PathBuf::from("x.toml")], &policy);
    let e = r.unwrap_err();
    assert_eq!(e.findings.len(), 2);
    assert!(e.findings.iter().all(|f| f.reason == Reason::NotAbsolute));
    assert_eq!(e.findings[0].role, Role::Library);
    assert_eq!(e.findings[1].role, Role::NamingFile);
}

#[test]
fn error_display_lists_one_finding_per_line() {
    let e = WritabilityError {
        findings: vec![
            Finding {
                path: PathBuf::from("a"),
                role: Role::Library,
                reason: Reason::NotAbsolute,
            },
            Finding {
                path: PathBuf::from("b"),
                role: Role::Directory,
                reason: Reason::NullDacl,
            },
        ],
    };
    assert_eq!(e.to_string().lines().count(), 2);
}

#[cfg(unix)]
mod unix {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    /// A tree `base/dir/lib.so` and `base/naming/x.toml` with clean modes.
    struct Tree {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        dir: PathBuf,
        lib: PathBuf,
        naming: PathBuf,
    }

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn tree() -> Tree {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let dir = base.join("dir");
        let naming_dir = base.join("naming");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(&naming_dir).unwrap();
        let lib = dir.join("lib.so");
        let naming = naming_dir.join("x.toml");
        fs::write(&lib, b"x").unwrap();
        fs::write(&naming, b"x").unwrap();
        for d in [&base, &dir, &naming_dir] {
            chmod(d, 0o755);
        }
        for f in [&lib, &naming] {
            chmod(f, 0o644);
        }
        Tree {
            _tmp: tmp,
            base,
            dir,
            lib,
            naming,
        }
    }

    fn policy() -> Policy {
        Policy::system().trusting_current_user()
    }

    fn check(t: &Tree) -> Result<(), WritabilityError> {
        check_writability_with(&t.lib, std::slice::from_ref(&t.naming), &policy())
    }

    #[test]
    fn clean_tree_passes() {
        let t = tree();
        let r = check(&t);
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn world_writable_library_is_found() {
        let t = tree();
        chmod(&t.lib, 0o666);
        let e = check(&t).unwrap_err();
        assert_eq!(e.findings.len(), 1);
        assert_eq!(e.findings[0].path, t.lib);
        assert_eq!(e.findings[0].role, Role::Library);
        assert!(matches!(
            e.findings[0].reason,
            Reason::WritableByRegularUsers(_)
        ));
    }

    #[test]
    fn group_writable_naming_file_is_found() {
        let t = tree();
        chmod(&t.naming, 0o664);
        let e = check(&t).unwrap_err();
        assert_eq!(e.findings.len(), 1);
        assert!(strictly_find(&e, &t.naming, Role::NamingFile));
    }

    #[test]
    fn files_alone_are_checked_without_a_library() {
        let t = tree();
        // The library is world-writable, but only the naming file is checked.
        chmod(&t.lib, 0o666);
        let files = std::slice::from_ref(&t.naming);
        check_files_with(files, &policy()).unwrap();
        chmod(&t.naming, 0o664);
        let e = check_files_with(files, &policy()).unwrap_err();
        assert_eq!(e.findings.len(), 1);
        assert!(strictly_find(&e, &t.naming, Role::NamingFile));
    }

    #[test]
    fn writable_ancestor_is_found_as_a_container_and_once() {
        let t = tree();
        chmod(&t.base, 0o777);
        let e = check(&t).unwrap_err();
        // Reached by the library walk and by the naming walk, reported once.
        assert_eq!(e.findings.len(), 1, "{e}");
        assert!(strictly_find(&e, &t.base, Role::Directory));
    }

    #[test]
    fn sticky_ancestor_passes() {
        let t = tree();
        chmod(&t.base, 0o1777);
        let r = check(&t);
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn sticky_library_directory_is_found() {
        let t = tree();
        chmod(&t.dir, 0o1777);
        let e = check(&t).unwrap_err();
        assert_eq!(e.findings.len(), 1);
        assert!(strictly_find(&e, &t.dir, Role::LibraryDirectory));
    }

    #[test]
    fn directory_shared_by_both_walks_keeps_the_stricter_role() {
        // The naming file sits in the library's directory.
        let t = tree();
        let naming = t.dir.join("x.toml");
        fs::write(&naming, b"x").unwrap();
        chmod(&naming, 0o644);
        chmod(&t.dir, 0o777);
        let e = check_writability_with(&t.lib, &[naming], &policy()).unwrap_err();
        assert_eq!(e.findings.len(), 1, "{e}");
        assert!(strictly_find(&e, &t.dir, Role::LibraryDirectory));
    }

    #[test]
    #[expect(
        unsafe_code,
        reason = "libc FFI with no safe std equivalent: `geteuid` reads the effective user id (ADR-502)"
    )]
    fn untrusted_owner_is_found() {
        // The same tree under the system policy alone: the fixtures belong to the test user,
        // which is not root unless the test runs as root.
        let t = tree();
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let e = check_writability_with(&t.lib, &[], &Policy::system()).unwrap_err();
        assert!(
            e.findings
                .iter()
                .any(|f| matches!(f.reason, Reason::UnprivilegedOwner(_)))
        );
    }

    /// A shared directory passes sticky and world-writable, but not world-writable without the
    /// sticky bit, and its ancestors are held to the same container rule.
    #[test]
    fn shared_directory_and_its_ancestors_are_judged_as_containers() {
        let t = tree();
        chmod(&t.dir, 0o1777);
        let r = check_shared_directory_with(&t.dir, &policy());
        assert!(r.is_ok(), "{r:?}");
        chmod(&t.dir, 0o777);
        let e = check_shared_directory_with(&t.dir, &policy()).unwrap_err();
        assert!(strictly_find(&e, &t.dir, Role::SharedDirectory), "{e}");
        chmod(&t.dir, 0o1777);
        chmod(&t.base, 0o777);
        let e = check_shared_directory_with(&t.dir, &policy()).unwrap_err();
        assert_eq!(found(&Err(e.clone())).len(), 1, "{e}");
        assert!(strictly_find(&e, &t.base, Role::Directory));
    }

    /// A shared directory that belongs to an account outside the policy is found: as a test
    /// user under the system policy, or as root once the directory is given to `nobody`.
    #[test]
    #[expect(
        unsafe_code,
        reason = "libc FFI with no safe std equivalent: `geteuid` reads the effective user id and `chown` gives the directory away (ADR-502)"
    )]
    fn shared_directory_of_an_untrusted_owner_is_found() {
        let t = tree();
        chmod(&t.dir, 0o1777);
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            let path = std::ffi::CString::new(t.dir.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `path` is a NUL-terminated string that lives across the call.
            assert_eq!(unsafe { libc::chown(path.as_ptr(), 65534, 65534) }, 0);
        }
        let e = check_shared_directory_with(&t.dir, &Policy::system()).unwrap_err();
        assert!(
            e.findings.iter().any(|f| f.path == t.dir
                && f.role == Role::SharedDirectory
                && matches!(f.reason, Reason::UnprivilegedOwner(_))),
            "{e}"
        );
    }

    /// A shared directory named through a link to `.` or `..` is the directory the walk reaches,
    /// judged by the container rule like any other.
    #[test]
    fn shared_directory_through_a_link_to_a_dot_entry_is_judged_where_it_ends() {
        let t = tree();
        for target in [".", ".."] {
            let link = t.dir.join(format!("link-{}", target.len()));
            symlink(target, &link).unwrap();
            let r = check_shared_directory_with(&link, &policy());
            assert!(r.is_ok(), "{target}: {r:?}");
        }
        chmod(&t.dir, 0o777);
        let e = check_shared_directory_with(&t.dir.join("link-1"), &policy()).unwrap_err();
        assert!(strictly_find(&e, &t.dir, Role::Directory), "{e}");
    }

    #[test]
    fn shared_directory_that_is_a_file_is_not_a_directory() {
        let t = tree();
        let e = check_shared_directory_with(&t.lib, &policy()).unwrap_err();
        assert_eq!(
            found(&Err(e)),
            [(Role::SharedDirectory, &Reason::NotADirectory)]
        );
    }

    #[test]
    fn symlinked_directory_is_followed() {
        let t = tree();
        let link = t.base.join("link");
        symlink(&t.dir, &link).unwrap();
        let via = link.join("lib.so");
        check_writability_with(&via, &[], &policy()).unwrap();
        // The directory the link points to is still checked, as the library directory.
        chmod(&t.dir, 0o777);
        let e = check_writability_with(&via, &[], &policy()).unwrap_err();
        assert!(strictly_find(&e, &t.dir, Role::LibraryDirectory));
    }

    #[test]
    fn symlinked_library_is_followed_and_the_link_is_not_judged_by_its_mode() {
        let t = tree();
        let link = t.base.join("lib-link.so");
        symlink(&t.lib, &link).unwrap();
        check_writability_with(&link, &[], &policy()).unwrap();
        chmod(&t.lib, 0o666);
        let e = check_writability_with(&link, &[], &policy()).unwrap_err();
        assert_eq!(e.findings.len(), 1);
        assert!(strictly_find(&e, &t.lib, Role::Library));
    }

    #[test]
    fn relative_link_and_dotdot_resolve() {
        let t = tree();
        let link = t.dir.join("rel.so");
        symlink("../dir/lib.so", &link).unwrap();
        check_writability_with(&link, &[], &policy()).unwrap();
        chmod(&t.lib, 0o666);
        let e = check_writability_with(&link, &[], &policy()).unwrap_err();
        assert!(strictly_find(&e, &t.lib, Role::Library));
    }

    #[test]
    fn link_back_into_a_sticky_library_directory_is_found() {
        // `dir/sub/l.so -> ../lib.so` loads from `dir`, which must get the library-directory
        // rule even though the walk first passed it as a container.
        let t = tree();
        let sub = t.dir.join("sub");
        fs::create_dir(&sub).unwrap();
        chmod(&sub, 0o755);
        let link = sub.join("l.so");
        symlink("../lib.so", &link).unwrap();
        check_writability_with(&link, &[], &policy()).unwrap();
        chmod(&t.dir, 0o1777);
        let e = check_writability_with(&link, &[], &policy()).unwrap_err();
        assert!(strictly_find(&e, &t.dir, Role::LibraryDirectory), "{e}");
    }

    #[test]
    fn dotdot_in_the_given_path_is_found() {
        let t = tree();
        let path = t.dir.join("..").join("dir").join("lib.so");
        let r = check_writability_with(&path, &[], &policy());
        assert_eq!(found(&r), [(Role::Library, &Reason::ParentComponent)]);
    }

    #[test]
    fn link_to_the_root_is_not_a_regular_file() {
        let t = tree();
        let link = t.dir.join("root.so");
        symlink("/", &link).unwrap();
        let r = check_writability_with(&link, &[], &policy());
        assert!(found(&r).contains(&(Role::Library, &Reason::NotARegularFile)));
    }

    #[test]
    fn link_loop_is_too_many_links() {
        let t = tree();
        let link = t.dir.join("loop.so");
        symlink(&link, &link).unwrap();
        let e = check_writability_with(&link, &[], &policy()).unwrap_err();
        assert!(e.findings.iter().any(|f| f.reason == Reason::TooManyLinks));
    }

    #[test]
    fn directory_as_library_is_not_a_regular_file() {
        let t = tree();
        let r = check_writability_with(&t.dir, &[], &policy());
        assert!(found(&r).contains(&(Role::Library, &Reason::NotARegularFile)));
    }

    #[test]
    fn missing_library_is_an_io_finding() {
        let t = tree();
        let r = check_writability_with(&t.dir.join("none.so"), &[], &policy());
        assert!(matches!(found(&r)[..], [(Role::Library, Reason::Io(_))]));
    }

    #[test]
    fn system_shell_passes_under_the_system_policy() {
        let sh = Path::new("/bin/sh");
        if !sh.exists() {
            return;
        }
        let r = check_writability(sh, &[]);
        assert!(r.is_ok(), "{r:?}");
    }
}

#[cfg(windows)]
mod windows {
    use std::process::Command;

    use super::*;

    const USERS: &str = "*S-1-5-32-545";

    struct Tree {
        _tmp: tempfile::TempDir,
        base: PathBuf,
        dir: PathBuf,
        lib: PathBuf,
    }

    fn tree() -> Tree {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let dir = base.join("dir");
        fs::create_dir(&dir).unwrap();
        let lib = dir.join("lib.dll");
        fs::write(&lib, b"x").unwrap();
        Tree {
            _tmp: tmp,
            base,
            dir,
            lib,
        }
    }

    fn grant(path: &Path, rights: &str) {
        let status = Command::new("icacls")
            .arg(path)
            .arg("/grant")
            .arg(format!("{USERS}:{rights}"))
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn check(t: &Tree) -> Result<(), WritabilityError> {
        check_writability_with(&t.lib, &[], &Policy::system().trusting_current_user())
    }

    #[test]
    fn clean_tree_passes() {
        let t = tree();
        let r = check(&t);
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn users_write_on_the_library_is_found() {
        let t = tree();
        grant(&t.lib, "(W)");
        let e = check(&t).unwrap_err();
        assert!(strictly_find(&e, &t.lib, Role::Library));
    }

    #[test]
    fn users_modify_on_an_ancestor_is_found() {
        let t = tree();
        grant(&t.base, "(M)");
        let e = check(&t).unwrap_err();
        assert!(strictly_find(&e, &t.base, Role::Directory));
    }

    #[test]
    fn add_only_passes_on_an_ancestor() {
        let t = tree();
        grant(&t.base, "(WD,AD)");
        let r = check(&t);
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    fn add_only_is_found_on_the_library_directory() {
        let t = tree();
        grant(&t.dir, "(WD,AD)");
        let e = check(&t).unwrap_err();
        assert!(strictly_find(&e, &t.dir, Role::LibraryDirectory));
    }

    #[test]
    fn junction_is_followed_to_its_target_directory() {
        // `base\jn` is a junction to `dir`; the library loaded through it lives in `dir`, so
        // `dir` must get the library-directory rule.
        let t = tree();
        let jn = t.base.join("jn");
        let status = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&jn)
            .arg(&t.dir)
            .status()
            .unwrap();
        assert!(status.success());
        let via = jn.join("lib.dll");
        let policy = Policy::system().trusting_current_user();
        let r = check_writability_with(&via, &[], &policy);
        assert!(r.is_ok(), "{r:?}");
        grant(&t.dir, "(WD,AD)");
        let e = check_writability_with(&via, &[], &policy).unwrap_err();
        assert!(
            e.findings
                .iter()
                .any(|f| f.role == Role::LibraryDirectory && f.path.ends_with("dir")),
            "{e}"
        );
    }

    #[test]
    fn system_library_passes_under_the_system_policy() {
        let dll = Path::new(r"C:\Windows\System32\kernel32.dll");
        let r = check_writability(dll, &[]);
        assert!(r.is_ok(), "{r:?}");
    }
}

mod owners {
    use super::*;

    #[test]
    fn a_uid_is_decimal_digits_only() {
        parse_uid("0").unwrap();
        parse_uid("4242").unwrap();
        parse_uid("4294967295").unwrap();
        for bad in ["", "-1", "+1", " 1", "1 ", "1a", "4294967296", "S-1-5-18"] {
            assert!(parse_uid(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_sid_has_the_s_1_prefix_and_decimal_parts() {
        assert_eq!(
            parse_sid("s-1-5-32-544").unwrap(),
            TrustedOwner(OwnerId::Sid("S-1-5-32-544".to_owned()))
        );
        parse_sid("S-1-5").unwrap();
        parse_sid("S-1-5-0").unwrap();
        parse_sid("S-1-5-4294967295-1-2-3-4-5-6-7-8-9-10-11-12-13-14").unwrap();
        for bad in [
            "",
            "S-1-",
            "S-1",
            "S-2-5",
            "S-1-5-",
            "S-1--5",
            "S-1-5-x",
            "S-1-+5",
            " S-1-5",
            "1000",
            "é-1-5",
            "S-1-5-018",
            "S-1-05-18",
            "S-1-5-4294967296",
            "S-1-5-1-2-3-4-5-6-7-8-9-10-11-12-13-14-15-16",
        ] {
            assert!(parse_sid(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn parse_takes_the_form_of_the_platform() {
        assert_eq!(TrustedOwner::parse("1000").is_ok(), cfg!(not(windows)));
        assert_eq!(TrustedOwner::parse("S-1-5-18").is_ok(), cfg!(windows));
    }

    #[test]
    fn a_policy_trusts_the_system_and_the_listed_owners_only() {
        let (listed, other) = if cfg!(windows) {
            ("S-1-5-21-1-2-3-1001", "S-1-5-21-1-2-3-1002")
        } else {
            ("4242", "4243")
        };
        let (listed, other) = (
            TrustedOwner::parse(listed).unwrap(),
            TrustedOwner::parse(other).unwrap(),
        );
        let policy = Policy::trusting(std::slice::from_ref(&listed));
        assert!(policy.trusts(&listed));
        assert!(!policy.trusts(&other));
        let system = TrustedOwner::parse(if cfg!(windows) { "S-1-5-18" } else { "0" }).unwrap();
        assert!(!policy.trusts(&system), "`trusting` adds no system owner");
        assert!(Policy::system().trusts(&system));
        let lock = Policy::for_lock_files(std::slice::from_ref(&listed)).unwrap();
        assert!(lock.trusts(&system) && lock.trusts(&listed) && !lock.trusts(&other));
    }

    #[test]
    fn the_owner_of_an_open_file_is_checked_against_the_policy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let file = fs::File::create(&path).unwrap();
        // The file is the process user's (or, for an elevated Windows token, the
        // Administrators group's), which `for_lock_files` always trusts.
        check_file_owner(&file, &Policy::for_lock_files(&[]).unwrap()).unwrap();
        let reopened = fs::File::open(&path).unwrap();
        // A policy of another account only refuses it, whoever runs the test.
        let elsewhere = if cfg!(windows) {
            "S-1-5-21-1-2-3-4242"
        } else {
            "4242"
        };
        let policy = Policy::trusting(&[TrustedOwner::parse(elsewhere).unwrap()]);
        let refused = check_file_owner(&reopened, &policy).unwrap_err();
        let OwnerError::Untrusted { owner } = refused else {
            panic!("expected an untrusted owner, got {refused:?}");
        };
        // Listing the file's own owner, as the refusal names it, passes.
        let id = owner.strip_prefix("uid ").unwrap_or(&owner);
        let listed = TrustedOwner::parse(id).unwrap();
        check_file_owner(&reopened, &Policy::trusting(&[listed])).unwrap();
    }
}
