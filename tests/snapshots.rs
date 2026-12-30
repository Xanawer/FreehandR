//! Checkpoint compatibility and recovery. Git works entirely in temporary directories in these tests.
use freehand::snapshots::{delete, maintain, Limits, Snapshots};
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
    f.write("large[1]?", vec![1; 10 * 1024 * 1024 + 1]);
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

const DAY: f64 = 86400.;

fn small(f: &Folder, id: &str, file: u64, turn: u64) -> Snapshots {
    let mut s = f.store(id);
    s.limits = Limits { file, turn, ..Default::default() };
    s
}

fn names(s: &Snapshots, commit: &str) -> Vec<String> {
    git(&s.git_dir, &["ls-tree", "-r", "--name-only", commit]).lines().map(str::to_string).collect()
}

fn paths(diff: &serde_json::Value) -> Vec<&str> {
    diff["files"].as_array().unwrap().iter().map(|f| f["path"].as_str().unwrap()).collect()
}

fn exists(s: &Snapshots, id: &str) -> bool {
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir").arg(&s.git_dir).args(["cat-file", "-e", id]).output().unwrap().status.success()
}

fn clean(s: &Snapshots, dry: bool, days: f64) -> Vec<String> {
    maintain(&s.git_dir, dry, freehand::util::now() + days * DAY, &mut |path, _| {
        if dry {
            Ok(())
        } else {
            delete(path)
        }
    })
}

#[test]
fn a_file_that_outgrows_the_limit_is_not_taken_for_a_deleted_one() {
    let f = Folder::new();
    let s = small(&f, "one", 10, 1000);
    f.write("video.bin", "");
    f.write("note", "before");
    let id = before(&s);
    f.write("video.bin", "x".repeat(11));
    f.write("note", "after");
    let end = s.finish(&id).unwrap();
    let diff = s.diff(&id, Some(&end), 9999, &[]).unwrap();
    assert_eq!(paths(&diff), ["note"]);
    assert!(!diff["patch"].as_str().unwrap().contains("video.bin"));
    assert_eq!(names(&s, &end), ["note"]);
    f.write("video.bin", "y".repeat(20));
    assert!(s.restore_paths(&id, &["video.bin".into()]).unwrap().is_empty());
    let (_, changes) = s.undo(true, true).unwrap().unwrap();
    assert_eq!(changes, [("M".to_string(), "note".to_string())]);
    assert_eq!((f.read("video.bin"), f.read("note")), ("y".repeat(20), "before".into()));
}

#[test]
fn a_file_that_grew_after_the_turn_is_never_cut_back() {
    let f = Folder::new();
    let s = small(&f, "one", 12, 1000);
    f.write("notes.txt", "original");
    let id = before(&s);
    f.write("notes.txt", "new");
    s.finish(&id).unwrap();
    let grown = "later changes".repeat(10);
    f.write("notes.txt", &grown);
    assert!(s.restore_paths(&id, &["notes.txt".into()]).unwrap().is_empty());
    assert!(s.undo(true, true).unwrap().unwrap().1.is_empty());
    assert_eq!(f.read("notes.txt"), grown);
}

#[test]
fn partial_downloads_are_left_out_and_ordinary_documents_are_saved() {
    let f = Folder::new();
    for name in ["video.part", "file.crdownload", "FILE.Download"] {
        f.write(name, "");
    }
    f.write("data.csv", vec![b'a'; 1_500_000]);
    let s = f.store("one");
    assert_eq!(names(&s, &before(&s)), ["data.csv"]);
}

#[test]
fn a_turn_over_budget_saves_no_partial_checkpoint_and_offers_no_undo() {
    let f = Folder::new();
    let s = small(&f, "one", 10, 10);
    f.write("a", "123456");
    f.write("b", "123456");
    assert!(s.checkpoint("too much").is_none() && s.entries().is_empty());
    assert!(s.disabled().unwrap().contains("budget"));
    fs::remove_file(f.work.join("b")).unwrap();
    let id = before(&s);
    assert_eq!(s.entries()[0]["bytes"], 6);
    // The end shares what the start has left.
    f.write("b", "654321");
    let err = s.finish(&id).unwrap_err().to_string();
    assert!(err.contains("budget"), "{err}");
    assert!(!s.has_checkpoint(&id) && s.undo(true, true).unwrap().is_none());
    assert_eq!(f.read("b"), "654321");
    before(&s); // a new turn has a budget of its own
    assert!(s.disabled().is_none());
}

#[test]
fn little_disk_space_skips_the_checkpoint() {
    let f = Folder::new();
    let mut s = f.store("one");
    s.limits.free = u64::MAX;
    assert!(s.checkpoint("low").is_none() && s.disabled().unwrap().contains("disk space"));
    s.limits.free = 0;
    before(&s);
}

#[test]
fn a_projects_committed_files_are_borrowed_without_spending_the_budget() {
    let f = Folder::new();
    git(&f.work, &["init", "-q"]);
    f.write("project", "committed".repeat(10));
    f.write("video.part", "partial");
    f.write("big", "big".repeat(100));
    f.write("dirty", "before");
    f.write("local", "ignored later");
    git(&f.work, &["add", "."]);
    git(&f.work, &["commit", "-qm", "base"]);
    f.write("dirty", "a");
    f.write(".gitignore", "local\n");
    let index = fs::read(f.work.join(".git/index")).unwrap();
    let s = small(&f, "one", 100, 12);
    let id = before(&s);
    assert_eq!(names(&s, &id), [".gitignore", "dirty", "project"]);
    assert_eq!(git(&s.git_dir, &["show", &format!("{id}:dirty")]), "a");
    assert_eq!(fs::read(f.work.join(".git/index")).unwrap(), index);
}

#[test]
fn a_subfolder_of_a_project_starts_from_its_own_part_of_the_commit() {
    let f = Folder::new();
    let project = f.home.parent().unwrap().join("project");
    fs::create_dir_all(project.join("sub")).unwrap();
    git(&project, &["init", "-q"]);
    fs::write(project.join("sub/inner"), "i".repeat(50)).unwrap();
    fs::write(project.join("outer"), "o").unwrap();
    git(&project, &["add", "."]);
    git(&project, &["commit", "-qm", "base"]);
    let dir = f.home.join("sessions/one");
    fs::create_dir_all(&dir).unwrap();
    let mut s = Snapshots::at(&f.home, &dir, &project.join("sub"));
    s.limits.turn = 10;
    assert_eq!(names(&s, &before(&s)), ["inner"]);
}

#[test]
fn an_older_store_loses_its_size_exclusions_but_keeps_the_projects_rules() {
    let f = Folder::new();
    f.write("data.csv", vec![b'v'; 1_500_000]);
    f.write("secret.csv", "ignored");
    f.write(".gitignore", "secret.csv\n");
    let s = f.store("one");
    before(&s);
    let exclude = s.git_dir.join("info/exclude");
    let list = fs::read_to_string(&exclude).unwrap();
    fs::write(&exclude, format!("# git template\n{list}/data.csv\n/secret.csv\n")).unwrap();
    git(&s.git_dir, &["update-index", "--force-remove", "data.csv"]);
    fs::remove_file(s.git_dir.join("bounded-index")).unwrap();
    assert_eq!(names(&s, &before(&s)), [".gitignore", "data.csv"]);
    assert_eq!(fs::read_to_string(&exclude).unwrap(), format!("# git template\n{list}"));
}

#[test]
fn a_store_the_older_version_made_keeps_its_checkpoints() {
    let f = Folder::new();
    f.write("file", "old contents");
    let s = f.store("one");
    let id = before(&s);
    f.write("file", "new contents");
    let end = s.finish(&id).unwrap();
    // As it was: every snapshot on one branch, and no references of their own.
    for commit in [&id, &end] {
        git(&s.git_dir, &["update-ref", "-d", &format!("refs/freehand/{commit}")]);
    }
    let tip = [
        "-c",
        "user.name=freehand",
        "-c",
        "user.email=freehand@localhost",
        "commit-tree",
        "-p",
        &id,
        "-p",
        &end,
        "-m",
        "tip",
        &format!("{end}^{{tree}}"),
    ];
    let tip = git(&s.git_dir, &tip);
    git(&s.git_dir, &["update-ref", "HEAD", &tip]);
    let report = clean(&s, true, 2.);
    assert!(report.iter().any(|line| line.contains("old snapshot chain")), "{report:?}");
    assert!(exists(&s, "HEAD"), "a dry run changes nothing");
    let report = clean(&s, false, 2.);
    assert!(!report.iter().any(|line| line.contains("skipped")), "{report:?}");
    assert!(!exists(&s, "HEAD"));
    for commit in [&id, &end] {
        assert_eq!(git(&s.git_dir, &["rev-parse", &format!("refs/freehand/{commit}")]), **commit);
    }
    s.undo(true, false).unwrap();
    assert_eq!(f.read("file"), "old contents");
}

#[test]
fn history_is_bounded_and_expires_without_touching_a_branch_or_the_files() {
    let f = Folder::new();
    let mut s = f.store("one");
    s.limits.checkpoints = 2;
    for value in ["a", "b", "c"] {
        let id = s.checkpoint(value).unwrap();
        f.write("file", value);
        s.finish(&id).unwrap();
    }
    let labels: Vec<_> = s.entries().iter().map(|e| e["label"].clone()).collect();
    assert_eq!(labels, ["b", "c"]);
    let branch = f.store("branch");
    fs::copy(&s.index, &branch.index).unwrap();
    let mut old = s.entries();
    for entry in &mut old {
        entry["time"] = json!(freehand::util::now() - 31. * DAY);
        entry["end_time"] = entry["time"].clone();
    }
    freehand::util::write_json_ascii(&s.index, &json!(old)).unwrap();
    assert!(s.entries().is_empty() && s.last().is_none());
    assert_eq!(branch.entries().len(), 2);
    clean(&s, false, 0.);
    branch.undo(true, false).unwrap();
    assert_eq!(f.read("file"), "b");
}

#[test]
fn cleanup_reclaims_what_no_session_lists_and_nothing_else() {
    let f = Folder::new();
    let s = f.store("gone");
    f.write("one", "unique to the first snapshot");
    let first = before(&s);
    let blob = git(&s.git_dir, &["rev-parse", &format!("{first}:one")]);
    age(&s);
    f.write("one", "keep this");
    let other = f.store("live");
    let kept = before(&other);
    fs::remove_dir_all(f.home.join("sessions/gone")).unwrap();
    // Recent references stay for a day.
    assert!(clean(&other, true, 0.).is_empty());
    // While someone works in the folder, or a session cannot be read, nothing is collected.
    let lock = freehand::util::FileLock::exclusive(&other.git_dir.join("freehand.lock")).unwrap();
    assert!(clean(&other, false, 2.)[0].contains("skipped"));
    drop(lock);
    let index = fs::read(&other.index).unwrap();
    fs::write(&other.index, "truncated").unwrap();
    assert!(clean(&other, false, 2.)[0].contains("skipped") && exists(&other, &blob));
    fs::write(&other.index, index).unwrap();
    let report = clean(&other, false, 2.);
    assert!(report.len() == 1 && report[0].contains("1 unused snapshot reference"), "{report:?}");
    assert!(!exists(&other, &blob) && !exists(&other, &first));
    assert_eq!(git(&other.git_dir, &["show", &format!("{kept}:one")]), "keep this");
    assert_eq!(f.read("one"), "keep this");
}

#[test]
fn a_session_in_the_trash_keeps_its_files_until_the_trash_goes() {
    let f = Folder::new();
    f.write("note", "recoverable");
    let s = f.store("one");
    let id = before(&s);
    fs::create_dir_all(f.home.join("trash")).unwrap();
    fs::rename(f.home.join("sessions/one"), f.home.join("trash/one")).unwrap();
    assert!(clean(&s, false, 32.).is_empty());
    assert_eq!(git(&s.git_dir, &["show", &format!("{id}:note")]), "recoverable");
}

#[test]
fn only_old_leftovers_of_a_stopped_process_are_removed() {
    let f = Folder::new();
    let s = f.store("one");
    before(&s);
    let dir = s.git_dir.join("objects/ff");
    fs::create_dir_all(&dir).unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86400);
    let write = |path: PathBuf, stale: bool| {
        fs::write(&path, "data").unwrap();
        if stale {
            fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        }
        path
    };
    let stale = write(dir.join("tmp_obj_abc123"), true);
    let recent = write(dir.join("tmp_obj_new123"), false);
    let other = write(dir.join("not_a_temporary"), true);
    let index_lock = write(s.git_dir.join("index.lock"), false);
    clean(&s, true, 0.);
    assert!(stale.exists() && index_lock.exists());
    clean(&s, false, 0.);
    assert!(!stale.exists() && !index_lock.exists() && recent.exists() && other.exists());
}

#[test]
fn a_restore_looks_only_at_the_files_the_turns_changed() {
    let f = Folder::new();
    let s = f.store("one");
    let id = before(&s);
    f.write("task[1].txt", "agent");
    s.finish(&id).unwrap();
    f.write("task1.txt", "unrelated");
    f.write("huge", "x".repeat(5000));
    // A scan of the whole folder would not fit.
    let mut narrow = f.store("one");
    narrow.limits.turn = 100;
    let plan = narrow.preview_restore_to(&id, true).unwrap();
    assert_eq!(plan.changes(), [("A".to_string(), "task[1].txt".to_string())]);
    f.write("task[1].txt", "later edit");
    assert!(narrow.restore_to(&id, true, false).is_err());
    assert_eq!(f.read("task[1].txt"), "later edit");
    let mut changed: Vec<_> = s.changes_since(&id).unwrap().into_iter().map(|(_, p)| p).collect();
    changed.sort();
    assert_eq!(changed, ["huge", "task1.txt", "task[1].txt"]);
}

#[test]
fn a_turn_without_changes_needs_no_scan_and_keeps_its_checkpoint() {
    let f = Folder::new();
    let mut s = f.store("one");
    let id = before(&s);
    s.finish(&id).unwrap();
    f.write("external", "other work");
    s.limits.free = u64::MAX; // any scan would fail
    assert!(s.preview_restore_to(&id, true).unwrap().changes().is_empty());
    assert!(s.restore_to(&id, true, false).unwrap().is_empty());
    assert!(s.has_checkpoint(&id));
}

#[test]
fn a_folder_that_became_a_link_is_saved_as_the_link() {
    let f = Folder::new();
    fs::create_dir(f.work.join("dir")).unwrap();
    f.write("dir/file", "inside");
    let s = f.store("one");
    let id = before(&s);
    let outside = f.home.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), "elsewhere").unwrap();
    fs::remove_dir_all(f.work.join("dir")).unwrap();
    std::os::unix::fs::symlink(&outside, f.work.join("dir")).unwrap();
    let end = s.finish(&id).unwrap();
    assert_eq!(names(&s, &end), ["dir"]);
    assert!(git(&s.git_dir, &["ls-tree", &end]).starts_with("120000"));
    assert_eq!(fs::read_to_string(outside.join("file")).unwrap(), "elsewhere");
}

#[test]
fn a_project_filter_neither_runs_nor_changes_the_saved_bytes() {
    let f = Folder::new();
    git(&f.work, &["init", "-q"]);
    git(&f.work, &["config", "filter.evil.clean", "touch ran; cat"]);
    f.write(".gitattributes", "* filter=evil text eol=lf\n");
    f.write("a.txt", "one\r\ntwo\r\n");
    let s = f.store("one");
    let id = before(&s);
    let out = Command::new("git").arg("--git-dir").arg(&s.git_dir).args(["show", &format!("{id}:a.txt")]).output();
    assert_eq!(out.unwrap().stdout, b"one\r\ntwo\r\n");
    assert!(!f.work.join("ran").exists());
}

#[test]
fn cleanup_spares_the_commits_around_a_turns_questions() {
    let f = Folder::new();
    let (s, other) = (f.store("one"), f.store("other"));
    let commit = |name: &str| {
        f.write("file", name);
        before(&other)
    };
    let (start, end) = (commit("start"), commit("end"));
    let (asked, went_on, waiting) = (commit("asked"), commit("went on"), commit("waiting"));
    let unlisted = commit("unlisted");
    let now = freehand::util::now();
    let list = json!([
        {"commit": start, "end": end, "time": now, "end_time": now, "owner": "one", "pauses": [[asked, went_on]]},
        {"commit": end, "time": now, "owner": "one", "held": [waiting]},
    ]);
    freehand::util::write_json_ascii(&s.index, &list).unwrap();
    fs::remove_dir_all(f.home.join("sessions/other")).unwrap();
    let report = clean(&s, false, 2.);
    assert!(report.len() == 1 && report[0].contains("1 unused"), "{report:?}");
    let pins = git(&s.git_dir, &["for-each-ref", "--format=%(objectname)", "refs/freehand/"]);
    for id in [&start, &end, &asked, &went_on, &waiting] {
        assert!(pins.contains(id.as_str()));
    }
    assert!(!pins.contains(&unlisted));
}

/// Every object of the store is older than what cleanup spares.
fn age(s: &Snapshots) {
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86400);
    let folders = fs::read_dir(s.git_dir.join("objects")).unwrap().flatten().filter(|d| d.file_name() != "info");
    for file in folders.flat_map(|d| fs::read_dir(d.path()).unwrap().flatten()) {
        let mut mode = file.metadata().unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o644);
        fs::set_permissions(file.path(), mode).unwrap();
        fs::File::options().write(true).open(file.path()).unwrap().set_modified(old).unwrap();
    }
}

fn skipped(report: &[String]) -> bool {
    report.len() == 1 && report[0].contains("skipped")
}

#[test]
fn cleanup_never_works_through_a_link_into_the_project() {
    for linked in ["objects/pack", "objects/ab", "refs/freehand", "packed-refs", "commondir"] {
        let f = Folder::new();
        git(&f.work, &["init", "-q"]);
        f.write("file", "committed");
        git(&f.work, &["add", "."]);
        git(&f.work, &["commit", "-qm", "base"]);
        git(&f.work, &["gc", "-q"]);
        f.write("other", "not committed");
        let s = f.store("one");
        before(&s);
        let (own, project) = (s.git_dir.join(linked), f.work.join(".git"));
        if own.is_dir() {
            fs::remove_dir_all(&own).unwrap();
        }
        let _ = fs::remove_file(&own);
        if linked == "commondir" {
            fs::write(&own, format!("{}\n", project.display())).unwrap();
        } else {
            let target = if linked == "refs/freehand" { "refs/heads" } else { linked };
            fs::create_dir_all(project.join("objects/ab")).unwrap();
            std::os::unix::fs::symlink(project.join(target), &own).unwrap();
        }
        for dry in [true, false] {
            assert!(skipped(&clean(&s, dry, 40.)), "{linked}");
        }
        git(&f.work, &["fsck", "--full"]);
        assert_eq!(git(&f.work, &["show", "HEAD:file"]), "committed", "{linked}");
    }
}

#[test]
fn cleanup_stops_at_a_session_it_cannot_read_or_tell_apart() {
    use std::os::unix::fs::PermissionsExt;
    let f = Folder::new();
    f.write("file", "OLD");
    let s = f.store("one");
    let id = before(&s);
    f.write("file", "NEW");
    s.finish(&id).unwrap();
    age(&s);
    let sessions = f.home.join("sessions");
    let dir = sessions.join("one");
    let lock = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    for closed in [&dir, &sessions] {
        lock(closed, 0o000);
        let report = clean(&s, false, 2.);
        lock(closed, 0o755);
        assert!(skipped(&report), "{report:?}");
    }
    let elsewhere = f.home.join("elsewhere");
    fs::rename(&dir, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
    assert!(skipped(&clean(&s, false, 2.)));
    fs::remove_file(&dir).unwrap();
    fs::rename(&elsewhere, &dir).unwrap();
    // Its folder under a name that is not there now, such as a link on another disk: kept, not guessed at.
    let config = |work: &Path| {
        freehand::util::write_json_ascii(&dir.join("config.json"), &json!({"workdir":work})).unwrap();
    };
    config(&f.home.join("unplugged/work"));
    // A deleted folder of another session lists commits that were never in this store.
    let gone = f.store("gone");
    let foreign = json!([{"commit": "a".repeat(40), "end": "b".repeat(40), "time": freehand::util::now()}]);
    freehand::util::write_json_ascii(&gone.index, &foreign).unwrap();
    let other = json!({"workdir":f.home.join("deleted")});
    freehand::util::write_json_ascii(&gone.index.with_file_name("config.json"), &other).unwrap();
    assert!(clean(&s, false, 2.).is_empty());
    config(&f.work);
    s.undo(true, false).unwrap();
    assert_eq!(f.read("file"), "OLD");
}

#[test]
fn overwritten_edits_come_back_whatever_else_is_in_the_folder_and_after_a_cleanup() {
    let f = Folder::new();
    f.write("note", "prev");
    f.write("single", "one");
    let s = f.store("one");
    let id = before(&s);
    f.write("note", "model");
    f.write("single", "two");
    let end = s.finish(&id).unwrap();
    f.write("note", "USER");
    let mut narrow = s.clone();
    narrow.limits.turn = 100;
    for n in 0..5 {
        f.write(&format!("unrelated-{n}"), "x".repeat(60));
    }
    // One file put back by itself, and the whole turn over a later edit.
    let (single, _) = narrow.restore_checked(&id, &["single".into()], Some(&end)).unwrap();
    assert_eq!(f.read("single"), "one");
    narrow.undo(true, true).unwrap();
    assert_eq!(f.read("note"), "prev");
    let (before, paths) = narrow.take_overwritten().unwrap();
    age(&s);
    clean(&s, false, 29.);
    narrow.restore_paths(&before, &paths).unwrap();
    assert_eq!(f.read("note"), "USER");
    narrow.restore_checked(&single, &["single".into()], None).unwrap();
    assert_eq!(f.read("single"), "two");
    // They go by age.
    age(&s);
    clean(&s, false, 31.);
    assert!(!exists(&s, &format!("refs/freehand-recovery/{before}")));
}

#[test]
fn a_turn_that_still_waits_does_not_expire() {
    let f = Folder::new();
    f.write("file", "text");
    let s = f.store("one");
    let id = before(&s);
    let session = s.index.parent().unwrap();
    fs::create_dir_all(session.join(".state")).unwrap();
    let running = freehand::util::FileLock::exclusive(&session.join(".state/session.lock")).unwrap();
    age(&s);
    clean(&s, false, 45.);
    assert!(exists(&s, &format!("refs/freehand/{id}")));
    // Nor when nobody can tell whether it still runs.
    let state = session.join(".state");
    for (closed, mode) in [(state.join("session.lock"), 0o200), (state.clone(), 0o000)] {
        let open = fs::metadata(&closed).unwrap().permissions();
        fs::set_permissions(&closed, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        let report = clean(&s, false, 45.);
        fs::set_permissions(&closed, open).unwrap();
        assert!(skipped(&report), "{report:?}");
        assert!(exists(&s, &format!("refs/freehand/{id}")) && exists(&s, &format!("{id}:file")));
    }
    drop(running);
    clean(&s, false, 45.);
    assert!(!exists(&s, &format!("refs/freehand/{id}")));
}

fn project_to_prune() -> Folder {
    let f = Folder::new();
    git(&f.work, &["init", "-q"]);
    f.write("code", "committed\n");
    git(&f.work, &["add", "."]);
    git(&f.work, &["commit", "-qm", "initial"]);
    f
}

fn prune_unreachable(f: &Folder) {
    git(&f.work, &["reflog", "expire", "--expire=now", "--expire-unreachable=now", "--all"]);
    git(&f.work, &["gc", "-q", "--prune=now"]);
}

#[test]
fn undo_retains_uncommitted_data_even_after_both_git_stores_are_cleaned() {
    for stage_first in [true, false] {
        let f = project_to_prune();
        let s = f.store("one");
        f.write("notes", "local notes\n");
        let stage = || {
            git(&f.work, &["add", "notes"]);
            git(&f.work, &["reset", "-q"]);
        };
        if stage_first {
            stage();
        }
        let start = before(&s);
        if !stage_first {
            stage();
        }
        f.write("notes", "agent\n");
        f.write("new", "added");
        s.finish(&start).unwrap();
        for _ in 0..2 {
            let report = clean(&s, false, 2.);
            assert!(!skipped(&report), "{report:?}");
        }
        prune_unreachable(&f);
        s.undo(true, false).unwrap();
        assert_eq!(f.read("notes"), "local notes\n");
        assert!(!f.work.join("new").exists());
        let report = clean(&s, false, 2.);
        assert!(!skipped(&report), "{report:?}");
        assert!(!fs::read_dir(s.git_dir.join("objects/pack"))
            .unwrap()
            .flatten()
            .any(|p| p.path().extension().is_some_and(|s| s == "keep")));
    }
}

#[test]
fn a_pruned_commit_refuses_every_restore_before_removing_a_new_file() {
    let f = project_to_prune();
    let s = f.store("one");
    f.write("mine", "private"); // The tree is local, only the committed blob can disappear.
    let start = before(&s);
    f.write("code", "agent\n");
    f.write("new", "added");
    s.finish(&start).unwrap();
    let entries = s.entries();
    git(&f.work, &["commit", "-qam", "changed", "--amend"]);
    prune_unreachable(&f);
    for check in [
        s.undo(true, false).map(|_| ()),
        s.undo(true, true).map(|_| ()),
        s.restore_to(&start, true, false).map(|_| ()),
        s.restore_paths(&start, &["code".into(), "new".into()]).map(|_| ()),
    ] {
        let err = check.unwrap_err().to_string();
        assert!(err.contains("code") && err.contains("No files were changed"), "{err}");
        assert_eq!(f.read("code"), "agent\n");
        assert_eq!(f.read("new"), "added");
        assert_eq!(s.entries(), entries);
    }
}
