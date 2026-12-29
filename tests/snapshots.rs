//! Checkpoint compatibility and recovery. Git works entirely in temporary directories in these tests.
use freehand::snapshots::Snapshots;
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Tester",
            "-c",
            "user.email=test@localhost",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}
struct Folder {
    _root: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
}
impl Folder {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        let work = root.path().join("work");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&home).unwrap();
        Self { _root: root, home, work }
    }
    fn store(&self, id: &str) -> Snapshots {
        let dir = self.home.join("sessions").join(id);
        fs::create_dir_all(&dir).unwrap();
        freehand::util::write_json_ascii(&dir.join("config.json"), &json!({"workdir":self.work})).unwrap();
        Snapshots::at(&self.home, &dir, &self.work)
    }
    fn write(&self, p: &str, data: impl AsRef<[u8]>) {
        fs::write(self.work.join(p), data).unwrap();
    }
    fn read(&self, p: &str) -> String {
        fs::read_to_string(self.work.join(p)).unwrap()
    }
}
fn before(s: &Snapshots) -> String {
    s.checkpoint("你好").unwrap_or_else(|| panic!("{:?}", s.disabled()))
}

#[test]
fn snapshots_are_shared_and_borrow_objects_but_leave_the_project_and_staged_files_alone() {
    let f = Folder::new();
    git(&f.work, &["init", "-q"]);
    f.write("draft.md", "staged");
    git(&f.work, &["add", "draft.md"]);
    git(&f.work, &["commit", "-qm", "initial"]);
    f.write("draft.md", "changes");
    git(&f.work, &["add", "draft.md"]);
    f.write("draft.md", "local");
    let status = git(&f.work, &["status", "--porcelain"]);
    let head = git(&f.work, &["rev-parse", "HEAD"]);
    let s = f.store("one");
    let id = before(&s);
    assert_eq!(f.store("two").git_dir, s.git_dir);
    assert!(fs::read_to_string(s.git_dir.join("objects/info/alternates")).unwrap().contains(".git/objects"));
    assert_eq!(git(&f.work, &["status", "--porcelain"]), status);
    assert_eq!(git(&f.work, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&f.work, &["show", ":draft.md"]), "changes");
    assert_eq!(f.read("draft.md"), "local");
    let raw = fs::read_to_string(&s.index).unwrap();
    assert!(raw.contains(r#"\u4f60\u597d"#));
    assert_eq!(s.entries()[0]["owner"], "one");
    assert_eq!(s.entries()[0]["commit"], id);
    assert!(s.changes_since(&id).unwrap().is_empty());
}

#[test]
fn ignore_large_and_generated_files_and_report_unicode_and_binary_diffs() {
    let f = Folder::new();
    f.write(".gitignore", "scratch/\n");
    for dir in ["scratch", "node_modules", "unborn"] {
        fs::create_dir(f.work.join(dir)).unwrap();
    }
    git(&f.work.join("unborn"), &["init", "-q"]);
    f.write("large[1]?", vec![1; 1024 * 1024 + 1]);
    f.write("file", "a\n");
    let s = f.store("session");
    let id = before(&s);
    f.write("large[1]?", "now small");
    f.write("node_modules/a", "ignored");
    f.write("scratch/s", "ignored");
    f.write("说明.md", "changed\n");
    f.write("file", "b\n");
    f.write("bin", b"\0\0");
    let end = s.finish(&id).unwrap();
    let diff = s.diff(&id, Some(&end), 9999, &[]).unwrap();
    assert_eq!(diff["files"].as_array().unwrap().len(), 3);
    assert_eq!(diff["files"][0]["binary"], true);
    assert_eq!(diff["files"][1]["status"], "M");
    assert_eq!(diff["files"][2]["path"], "说明.md");
    assert!(diff["patch"].as_str().unwrap().contains("b/说明.md"));
    let one = s.diff(&id, Some(&end), 20, &["说明.md".into()]).unwrap();
    assert_eq!(one["cut"], true);
    assert_eq!(one["files"].as_array().unwrap().len(), 1);
    assert_eq!(s.last().unwrap()["end"], end);
    assert!(s.diff("--help", Some(&end), 20, &[]).is_err());
}

#[test]
fn older_sessions_keep_their_private_store_and_sensitive_roots_are_off_limits() {
    let f = Folder::new();
    let d = f.home.join("sessions/earlier/snapshots.git");
    fs::create_dir_all(&d).unwrap();
    git(&d, &["init", "--bare", "-q"]);
    let s = f.store("earlier");
    assert_eq!(s.git_dir, d);
    assert!(Snapshots::at(&f.home, &d, Path::new("/")).checkpoint("off").is_none());
    assert!(Snapshots::at(&f.home, &d, &freehand::util::home_dir()).checkpoint("off").is_none());
}

#[test]
fn undo_merges_later_edits_and_preserves_edits_between_turns() {
    let f = Folder::new();
    let s = f.store("a");
    let lines = (1..=16).map(|n| format!("line {n}\n")).collect::<String>();
    f.write("a", &lines);
    let first = before(&s);
    let agent = lines.replace("line 2\n", "agent 2\n");
    f.write("a", &agent);
    s.finish(&first).unwrap();
    let together = agent.replace("line 7\n", "person 7\n");
    f.write("a", &together);
    f.write("between", "mine");
    let second = before(&s);
    f.write("a", together.replace("line 12\n", "agent 12\n"));
    f.write("added", "new");
    s.finish(&second).unwrap();
    f.write("other", "mine too");
    let plan = s.preview_restore_to(&first, true).unwrap();
    let files = plan.files().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["kept"], true);
    assert_eq!(files[0]["added"], 2);
    assert!(plan.conflicts().is_empty());
    s.apply(plan, false).unwrap();
    assert_eq!(f.read("a"), lines.replace("line 7\n", "person 7\n"));
    assert_eq!(f.read("between"), "mine");
    assert_eq!(f.read("other"), "mine too");
    assert!(!f.work.join("added").exists());
    assert!(s.entries().is_empty());
}

#[test]
fn conflicts_stop_the_whole_operation_and_explicit_overwrites_can_be_put_back() {
    let f = Folder::new();
    let s = f.store("a");
    f.write("same", "before\n");
    f.write("image.bin", b"\0first");
    f.write("removed", "important");
    let id = before(&s);
    f.write("same", "agent\n");
    f.write("image.bin", b"\0second");
    f.write("first", "created");
    fs::remove_file(f.work.join("removed")).unwrap();
    s.finish(&id).unwrap();
    f.write("same", "mine\n");
    f.write("image.bin", b"\0third");
    let plan = s.preview_restore_to(&id, true).unwrap();
    assert_eq!(plan.conflicts(), ["image.bin", "same"]);
    assert!(matches!(s.apply(plan, false), Err(freehand::snapshots::Error::Conflict(_))));
    assert_eq!(f.read("same"), "mine\n");
    assert_eq!(f.read("first"), "created");
    assert_eq!(s.entries().len(), 1);
    s.undo(true, true).unwrap();
    assert_eq!(f.read("same"), "before\n");
    assert_eq!(f.read("removed"), "important");
    assert!(!f.work.join("first").exists());
    let (before, paths) = s.take_overwritten().unwrap();
    s.restore_paths(&before, &paths).unwrap();
    assert_eq!(f.read("same"), "mine\n");
    assert_eq!(fs::read(f.work.join("image.bin")).unwrap(), b"\0third");
}

#[test]
fn a_change_during_confirmation_or_an_overlapping_session_stops_restore() {
    let f = Folder::new();
    let s = f.store("one");
    let id = before(&s);
    f.write("note", "1");
    s.finish(&id).unwrap();
    let plan = s.preview_restore_to(&id, true).unwrap();
    f.write("note", "2");
    assert!(s.apply(plan, true).is_err());
    assert_eq!(f.read("note"), "2");
    let other = f.store("two");
    let id = before(&s);
    f.write("next", "a");
    let another = before(&other);
    f.write("next", "b");
    other.finish(&another).unwrap();
    s.finish(&id).unwrap();
    assert!(s.undo(true, true).unwrap_err().to_string().contains("overlapped"));
    assert_eq!(f.read("next"), "b");
}

#[test]
fn nested_repositories_symlink_parents_and_untracked_children_are_not_erased() {
    let f = Folder::new();
    let s = f.store("one");
    f.write("file", "old");
    let id = before(&s);
    fs::remove_file(f.work.join("file")).unwrap();
    s.finish(&id).unwrap();
    fs::create_dir(f.work.join("file")).unwrap();
    f.write("file/saved.pyc", "personal");
    assert!(s.undo(true, true).is_err());
    assert_eq!(f.read("file/saved.pyc"), "personal");
    git(&f.work.join("file"), &["init", "-q"]);
    let err = s.undo(true, true).unwrap_err().to_string();
    assert!(err.contains("nested Git repository"), "{err}");
    assert!(f.work.join("file/.git/HEAD").exists());
    assert_eq!(s.entries().len(), 1);
    fs::create_dir(f.work.join("folder")).unwrap();
    f.write("folder/other", "old");
    let id = before(&s);
    fs::remove_file(f.work.join("folder/other")).unwrap();
    fs::remove_dir(f.work.join("folder")).unwrap();
    s.finish(&id).unwrap();
    let outside = f.home.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("other"), "safe").unwrap();
    std::os::unix::fs::symlink(&outside, f.work.join("folder")).unwrap();
    assert!(s.undo(true, true).is_err());
    assert_eq!(fs::read_to_string(outside.join("other")).unwrap(), "safe");
}

#[test]
fn executable_files_links_and_literal_pathspecs_survive_a_round_trip() {
    use std::os::unix::fs::PermissionsExt;
    let f = Folder::new();
    let s = f.store("one");
    f.write(":foo[1]", "old");
    fs::set_permissions(f.work.join(":foo[1]"), fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(":foo[1]", f.work.join("link")).unwrap();
    let id = before(&s);
    fs::remove_file(f.work.join("link")).unwrap();
    fs::remove_file(f.work.join(":foo[1]")).unwrap();
    s.finish(&id).unwrap();
    s.undo(true, false).unwrap();
    assert_eq!(f.read("link"), "old");
    assert!(f.work.join("link").is_symlink());
    assert_ne!(fs::metadata(f.work.join("link")).unwrap().permissions().mode() & 0o111, 0);
}

#[test]
fn a_home_inside_the_working_folder_is_never_snapshotted_or_restored() {
    for folder_name in ["freehand-home", "private [a]* folder", "[cache]", "data/home"] {
        check_nested_data(folder_name);
    }
}

fn check_nested_data(folder_name: &str) {
    let folder = Folder::new();
    let home = folder.work.join(folder_name);
    let dir = home.join("sessions").join("abc");
    std::fs::create_dir_all(&dir).unwrap();
    folder.write("made.txt", "before");
    if folder_name == "data/home" {
        folder.write(".gitignore", "!data/home/\n!data/home/**\n");
    }
    std::fs::write(home.join("private"), "local state").unwrap();
    let snaps = Snapshots::at(&home, &dir, &folder.work);
    let start = snaps.checkpoint("before");
    assert!(start.is_some(), "{:?}", snaps.disabled());
    let start = start.unwrap();
    folder.write("made.txt", "after");
    std::fs::write(home.join("private"), "keep this").unwrap();
    let end = snaps.finish(&start).unwrap();
    for id in [&start, &end] {
        let tree = git(&snaps.git_dir, &["ls-tree", "-r", "--name-only", id]);
        assert!(tree.lines().all(|name| matches!(name, "made.txt" | ".gitignore")), "{tree}");
    }
    let report = snaps.diff(&start, Some(&end), 1000, &[]).unwrap();
    assert_eq!(report["files"].as_array().unwrap().len(), 1);
    assert_eq!(report["files"][0]["path"], "made.txt");
    snaps.restore_to(&start, true, false).unwrap();
    assert_eq!(std::fs::read_to_string(home.join("private")).unwrap(), "keep this");
    assert_eq!(std::fs::read_to_string(folder.work.join("made.txt")).unwrap(), "before");
}

#[test]
fn a_file_ignored_when_the_turn_began_is_not_removed_by_undo() {
    let f = Folder::new();
    f.write(".gitignore", "secret.txt\nlogs/\n");
    f.write("secret.txt", "keep me");
    fs::create_dir(f.work.join("logs")).unwrap();
    f.write("logs/a.log", "old");
    let s = f.store("one");
    let id = before(&s);
    f.write(".gitignore", "");
    f.write("new.txt", "made by the agent");
    s.finish(&id).unwrap();
    let changed: Vec<_> = s.changes_since(&id).unwrap().into_iter().map(|(_, p)| p).collect();
    assert_eq!(changed, [".gitignore", "new.txt"]);
    let end = s.last().unwrap()["end"].as_str().unwrap().to_string();
    let diff = s.diff(&id, Some(&end), 10_000, &[]).unwrap();
    let shown: Vec<_> = diff["files"].as_array().unwrap().iter().map(|f| f["path"].clone()).collect();
    assert_eq!(shown, [".gitignore", "new.txt"]);
    let patch = diff["patch"].as_str().unwrap();
    assert!(patch.contains("made by the agent") && !patch.contains("keep me") && !patch.contains("a.log"), "{patch}");
    s.undo(true, false).unwrap();
    assert_eq!(f.read("secret.txt"), "keep me");
    assert_eq!(f.read("logs/a.log"), "old");
    assert!(!f.work.join("new.txt").exists());
}

#[test]
fn undo_never_deletes_what_took_a_removed_files_place() {
    let f = Folder::new();
    f.write(".gitignore", "*.bin\n");
    f.write("data", "text");
    let s = f.store("one");
    let id = before(&s);
    fs::remove_file(f.work.join("data")).unwrap();
    s.finish(&id).unwrap();
    fs::create_dir(f.work.join("data")).unwrap();
    f.write("data/precious.bin", "not in any snapshot");
    for force in [false, true] {
        let err = s.undo(true, force).unwrap_err().to_string();
        assert!(err.contains("in the way") && err.contains("data"), "{err}");
    }
    assert_eq!(f.read("data/precious.bin"), "not in any snapshot");
    fs::rename(f.work.join("data"), f.work.join("moved")).unwrap();
    s.undo(true, false).unwrap();
    assert_eq!(f.read("data"), "text");
}

#[test]
fn a_reviewed_file_is_restored_only_as_it_was_shown_and_can_come_back() {
    let f = Folder::new();
    f.write("a.txt", "one\n");
    let s = f.store("one");
    let id = before(&s);
    f.write("a.txt", "two\n");
    let shown = s.finish(&id).unwrap();
    f.write("a.txt", "three\n");
    let paths = ["a.txt".to_string()];
    assert!(s.restore_checked(&id, &paths, Some(&shown)).is_err());
    assert_eq!(f.read("a.txt"), "three\n");
    let (now, _) = s.restore_checked(&id, &paths, None).unwrap();
    assert_eq!(f.read("a.txt"), "one\n");
    s.restore_checked(&now, &paths, Some(&id)).unwrap();
    assert_eq!(f.read("a.txt"), "three\n");
}

#[test]
fn a_line_ending_change_does_not_hide_the_edited_lines() {
    let f = Folder::new();
    f.write("a.txt", "one\r\ntwo\r\nthree\r\n");
    f.write("only-endings.txt", "x\r\n");
    let s = f.store("one");
    let id = before(&s);
    f.write("a.txt", "one\nTWO\nthree\n");
    let end = s.finish(&id).unwrap();
    let diff = s.diff(&id, Some(&end), 10_000, &[]).unwrap();
    assert_eq!((&diff["files"][0]["added"], &diff["files"][0]["deleted"]), (&json!(1), &json!(1)));
    // Where that would hide a changed file, the exact diff stays.
    f.write("only-endings.txt", "x\n");
    let diff = s.diff(&id, None, 10_000, &[]).unwrap();
    assert_eq!(diff["files"].as_array().unwrap().len(), 2);
    assert_eq!(diff["files"][0]["added"], 3);
}
