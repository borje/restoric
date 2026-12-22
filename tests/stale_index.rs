//! A snapshot made after the repository was opened: its trees aren't in the
//! index loaded at open, and must still be readable (restoric reloads the
//! snapshot list every 5 minutes while it runs). Skipped, with a note, when
//! restic isn't installed.

use std::path::Path;
use std::process::Command;

use restoric::repo::Repo;
use restoric::repo::rustic::{OpenOptions, RusticRepo};

fn restic(dir: &Path, args: &[&str]) -> bool {
    Command::new("restic")
        .args(args)
        .env("RESTIC_REPOSITORY", dir.join("repo"))
        .env("RESTIC_PASSWORD", "restoric")
        .output()
        .is_ok_and(|o| o.status.success())
}

#[test]
fn tree_of_a_snapshot_made_after_open() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    if !restic(d, &["version"]) {
        eprintln!("restic not installed: skipping");
        return;
    }
    let src = d.join("src");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a.txt"), "one\n").unwrap();
    assert!(restic(d, &["init", "--quiet"]));
    assert!(restic(d, &["backup", "--quiet", src.to_str().unwrap()]));

    let repo = RusticRepo::open(&OpenOptions {
        repo: Some(d.join("repo").to_string_lossy().into_owned()),
        password: Some(String::from("restoric").into()),
        cache_dir: Some(d.join("rustic-cache")),
        ..OpenOptions::default()
    })
    .unwrap();

    std::fs::write(src.join("a.txt"), "two\n").unwrap();
    assert!(restic(d, &["backup", "--quiet", src.to_str().unwrap()]));

    let snaps = repo.snapshots().unwrap();
    assert_eq!(snaps.len(), 2);
    let newest = snaps.iter().max_by_key(|s| s.time).unwrap();
    repo.tree(&newest.tree).unwrap();
}
