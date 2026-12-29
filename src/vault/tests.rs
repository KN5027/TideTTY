use super::*;
const FP: &str = "SHA256:Test/Fingerprint";

#[test]
fn password_is_shared_across_windows_but_bound_to_an_exact_identity() {
    let p = Profile::parse("window.example", "22", "Guest", "").unwrap();
    write(&p, FP, " test ").unwrap();
    std::thread::spawn(|| {
        let p = Profile::parse("WINDOW.EXAMPLE.", "22", "Guest", "").unwrap();
        assert!(read(&p, FP).unwrap().unwrap().as_str() == " test ");
        write(&p, FP, "更新").unwrap();
    })
    .join()
    .unwrap();

    for other in [
        Profile {
            port: 2222,
            ..p.clone()
        },
        Profile {
            host: "other.example".into(),
            ..p.clone()
        },
        Profile {
            user: "guest".into(),
            ..p.clone()
        },
    ] {
        assert!(read(&other, FP).unwrap().is_none());
    }
    let changed = "SHA256:test/Fingerprint";
    assert!(read(&p, changed).unwrap().is_none());
    write(&p, changed, "另一台主机").unwrap();
    delete(&p, changed).unwrap();
    assert!(read(&p, FP).unwrap().unwrap().as_str() == "更新");
    delete(&p, FP).unwrap();
    delete(&p, FP).unwrap();
    assert!(read(&p, FP).unwrap().is_none());
}

#[test]
fn ipv6_and_delimiters_do_not_confuse_accounts() {
    let p = Profile::parse("[0:0:0:0:0:0:0:1]", "22", "a/b", "").unwrap();
    let short = Profile::parse("::1", "22", "a/b", "").unwrap();
    let other = Profile::parse("::1", "22", "a", "").unwrap();
    assert_eq!(account(&p, "c"), account(&short, "c"));
    assert_ne!(account(&p, "c"), account(&other, "b/c"));
}

#[test]
fn rejects_missing_fingerprints_keyfiles_and_empty_passwords() {
    let p = Profile::parse("guard.example", "22", "guest", "").unwrap();
    for fp in ["", "  ", "bad\nvalue"] {
        assert!(write(&p, fp, "test").is_err());
        assert!(read(&p, fp).is_err());
        assert!(delete(&p, fp).is_err());
    }
    assert!(write(&p, FP, "").is_err());
    assert!(read(&p, FP).unwrap().is_none());
    let key = Profile {
        key_file: Some("~/key".into()),
        ..p
    };
    assert!(write(&key, FP, "test").is_err());
    assert!(read(&key, FP).is_err());
    assert!(delete(&key, FP).is_err());
}

use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    process::Command,
    sync::Barrier,
    thread,
};

fn fixture(user: &str) -> Entry {
    let p = Profile::parse("storage.example", "22", user, "").unwrap();
    Entry::new(&p, FP).unwrap()
}

fn paths(root: &Path, entry: &Entry) -> (PathBuf, PathBuf) {
    (
        root.join("TideTTY").join(files::RECORDS).join(&entry.id),
        root.join(files::KEYS).join(&entry.id),
    )
}

#[test]
fn records_are_private_encrypted_and_fresh_even_on_identical_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let entry = fixture("private");
    let value = "  fixture 密码 with spaces  ";
    assert!(entry.read(root).unwrap().is_none());
    entry.delete(root).unwrap();
    assert_eq!(fs::read_dir(root).unwrap().count(), 0);
    entry.write(root, value).unwrap();
    let (record, key) = paths(root, &entry);
    for file in [&record, &key] {
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            file.parent().unwrap().metadata().unwrap().mode() & 0o777,
            0o700
        );
        assert!(
            !fs::read(file)
                .unwrap()
                .windows(value.len())
                .any(|w| w == value.as_bytes())
        );
    }
    assert_eq!(key.metadata().unwrap().len(), KEY_LEN as u64);
    let first = fs::read(&record).unwrap();
    entry.write(root, value).unwrap();
    assert_ne!(first[..NONCE_LEN], fs::read(&record).unwrap()[..NONCE_LEN]);
    assert!(entry.read(root).unwrap().unwrap().as_str() == value);
    entry.delete(root).unwrap();
    assert!(!key.exists() && !record.exists());
}

#[test]
fn damaged_or_missing_key_requires_explicit_forget_before_resaving() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let entry = fixture("lost");
    let (record, key) = paths(root, &entry);
    for payload in [Some(vec![]), Some(vec![0u8; 32]), Some(vec![1; 33]), None] {
        entry.write(root, "temporary").unwrap();
        let before = fs::read(&record).unwrap();
        match payload {
            Some(data) => fs::write(&key, data).unwrap(),
            None => fs::remove_file(&key).unwrap(),
        }
        assert!(entry.read(root).is_err());
        assert!(entry.write(root, "new").is_err());
        assert_eq!(before, fs::read(&record).unwrap());
        entry.delete(root).unwrap();
        assert!(!key.exists() && !record.exists());
    }
    entry.write(root, "recovered").unwrap();
    assert!(entry.read(root).unwrap().unwrap().as_str() == "recovered");
}

#[test]
fn altered_records_and_swapping_both_files_cannot_cross_accounts() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let a = fixture("alpha");
    let b = fixture("beta");
    a.write(root, "fixture-alpha").unwrap();
    b.write(root, "fixture-beta").unwrap();
    let (record_a, key_a) = paths(root, &a);
    let (record_b, key_b) = paths(root, &b);
    assert!(fs::read(&key_a).unwrap() != fs::read(&key_b).unwrap());
    let mut modified = fs::read(&record_a).unwrap();
    modified[NONCE_LEN] ^= 1;
    for data in [modified, vec![], vec![1; 11], vec![0; MAX_PASSWORD + 64]] {
        fs::write(&record_a, data).unwrap();
        assert!(a.read(root).is_err());
        assert!(a.write(root, "replacement").is_err());
    }
    fs::copy(&record_b, &record_a).unwrap();
    fs::copy(&key_b, &key_a).unwrap();
    assert!(a.read(root).is_err());
    a.delete(root).unwrap();
    assert!(b.read(root).unwrap().unwrap().as_str() == "fixture-beta");
}

#[test]
fn rejects_links_and_exposed_files_without_writing_through_them() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let entry = fixture("links");
    let (record, key) = paths(root, &entry);
    let target = root.join("elsewhere");
    fs::create_dir(&target).unwrap();
    symlink(&target, root.join("TideTTY")).unwrap();
    assert!(entry.write(root, "temporary").is_err());
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
    fs::remove_file(root.join("TideTTY")).unwrap();
    entry.write(root, "temporary").unwrap();
    for file in [&record, &key] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(entry.read(root).is_err());
        assert!(entry.write(root, "ignored").is_err());
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
        let saved = target.join("original");
        fs::rename(file, &saved).unwrap();
        symlink(&saved, file).unwrap();
        assert!(entry.read(root).is_err());
        assert!(entry.write(root, "ignored").is_err());
        fs::remove_file(file).unwrap();
        fs::rename(&saved, file).unwrap();
    }
    assert!(entry.read(root).unwrap().unwrap().as_str() == "temporary");
}

#[test]
fn simultaneous_first_writes_publish_one_consistent_account() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let entry = fixture("race");
    let start = Barrier::new(8);
    thread::scope(|scope| {
        for index in 0..8 {
            let (entry, start) = (&entry, &start);
            scope.spawn(move || {
                start.wait();
                entry.write(root, &format!("fixture-{index}")).unwrap();
                assert!(entry.read(root).unwrap().unwrap().starts_with("fixture-"));
            });
        }
    });
    for path in [
        root.join("TideTTY").join(files::RECORDS),
        root.join(files::KEYS),
    ] {
        assert_eq!(fs::read_dir(path).unwrap().count(), 1);
    }
    assert!(entry.read(root).unwrap().unwrap().starts_with("fixture-"));
}

#[test]
fn saved_password_survives_a_fresh_process() {
    // The child only reads an isolated fixture under the parent's temporary cwd.
    let entry = fixture("restart");
    if std::env::var_os("TIDETTY_TEST_REOPEN").is_some() {
        assert!(entry.read(Path::new(".")).unwrap().unwrap().as_str() == "fresh process fixture");
        println!("fixture-reopened");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    entry.write(tmp.path(), "fresh process fixture").unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "vault::tests::saved_password_survives_a_fresh_process",
            "--nocapture",
        ])
        .current_dir(tmp.path())
        .env("TIDETTY_TEST_REOPEN", "1")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("fixture-reopened"));
}
