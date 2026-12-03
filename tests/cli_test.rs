use assert_cmd::Command;
use predicates::prelude::*;

#[test]
fn nonexistent_file_exits_with_error() {
    Command::cargo_bin("birta")
        .unwrap()
        .arg("nonexistent.md")
        .assert()
        .failure()
        .stderr(predicate::str::contains("file not found"));
}

#[test]
fn help_flag_exits_successfully() {
    Command::cargo_bin("birta")
        .unwrap()
        .arg("--help")
        .assert()
        .success();
}

#[test]
fn version_flag_shows_version() {
    Command::cargo_bin("birta")
        .unwrap()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("birta"));
}

#[test]
fn diff_needs_a_file() {
    Command::cargo_bin("birta")
        .unwrap()
        .args(["--diff"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("value is required"));
}

#[test]
fn diff_reports_a_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let new = dir.path().join("b.md");
    std::fs::write(&new, "# B\n").unwrap();
    Command::cargo_bin("birta")
        .unwrap()
        .arg("--diff")
        .arg(dir.path().join("missing.md"))
        .arg(&new)
        .assert()
        .failure()
        .stderr(predicate::str::contains("file not found"));
}

#[test]
fn diff_rejects_a_third_file() {
    Command::cargo_bin("birta")
        .unwrap()
        .args(["--diff", "a.md", "b.md", "file.md"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
}

#[test]
fn diff_layout_requires_diff() {
    Command::cargo_bin("birta")
        .unwrap()
        .args(["--diff-layout", "split", "file.md"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--diff-layout needs --diff"));
}

#[test]
fn diff_rejects_a_second_diff_flag() {
    Command::cargo_bin("birta")
        .unwrap()
        .args(["--diff", "a.md", "b.md", "--diff", "c.md", "d.md"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used multiple times"));
}

#[test]
fn diff_reports_an_unreadable_side_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let (bad, good) = (dir.path().join("bad.md"), dir.path().join("good.md"));
    std::fs::write(&bad, b"\xff\xfe not utf-8").unwrap();
    std::fs::write(&good, "# Good\n").unwrap();
    Command::cargo_bin("birta")
        .unwrap()
        .args(["--no-open", "--diff"])
        .arg(&bad)
        .arg(&good)
        .assert()
        .failure()
        .stderr(predicate::str::contains("could not read").and(predicate::str::contains("bad.md")))
        .stderr(predicate::str::contains("serving").not());
}

/// A repo whose `notes.md` went from "# One" to "# Two" in its last commit.
fn git_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::write(dir.path().join("docs/notes.md"), "# One\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    std::fs::write(dir.path().join("docs/notes.md"), "# Two\n").unwrap();
    git(&["commit", "-qam", "two"]);
    dir
}

/// Run `birta --no-open --diff ARGS` in `dir`, stopping it once it serves.
/// HOME points at `dir` so a developer's own config can't change the port.
fn diff_in(dir: &std::path::Path, args: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("birta")
        .unwrap()
        .current_dir(dir)
        .env("HOME", dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["--no-open", "--port", "0", "--diff"])
        .args(args)
        .timeout(std::time::Duration::from_secs(5))
        .assert()
}

#[test]
fn diff_reads_a_revision_relative_to_the_current_directory() {
    let repo = git_repo();
    diff_in(&repo.path().join("docs"), &["HEAD~1:notes.md", "notes.md"]).stderr(
        predicate::str::contains("serving HEAD~1:notes.md \u{2194} notes.md"),
    );
}

#[test]
fn diff_compares_two_revisions() {
    let repo = git_repo();
    diff_in(repo.path(), &["HEAD~1:docs/notes.md", "HEAD:docs/notes.md"]).stderr(
        predicate::str::contains("serving HEAD~1:docs/notes.md \u{2194} HEAD:docs/notes.md"),
    );
}

#[test]
fn diff_with_one_file_compares_with_head_and_says_when_clean() {
    let repo = git_repo();
    diff_in(&repo.path().join("docs"), &["notes.md"])
        .stderr(predicate::str::contains(
            "serving HEAD:notes.md \u{2194} notes.md",
        ))
        .stderr(predicate::str::contains("notes.md matches HEAD"))
        .stderr(predicate::str::contains(
            "birta --diff HEAD~1:notes.md notes.md",
        ));
}

#[test]
fn diff_with_one_edited_file_does_not_call_it_clean() {
    let repo = git_repo();
    std::fs::write(repo.path().join("docs/notes.md"), "# Three\n").unwrap();
    diff_in(&repo.path().join("docs"), &["notes.md"])
        .stderr(predicate::str::contains("serving HEAD:notes.md"))
        .stderr(predicate::str::contains("matches HEAD").not());
}

#[test]
fn diff_prefers_an_existing_file_with_a_colon() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("HEAD:notes.md"), "# A\n").unwrap();
    std::fs::write(dir.path().join("notes.md"), "# B\n").unwrap();
    diff_in(dir.path(), &["HEAD:notes.md", "notes.md"]).stderr(predicate::str::contains(
        "serving HEAD:notes.md \u{2194} notes.md",
    ));
}

#[test]
fn diff_reports_git_errors() {
    let repo = git_repo();
    let docs = repo.path().join("docs");
    let cases: &[(&[&str], &str)] = &[
        (
            &["HEAD~9:notes.md", "notes.md"],
            "HEAD~9 is not a known revision",
        ),
        (&["HEAD:../../x.md", "notes.md"], "outside the repository"),
        (
            &["HEAD:missing.md", "notes.md"],
            "missing.md does not exist in HEAD",
        ),
        (
            &["HEAD:.", "notes.md"],
            "not a folder and a file: HEAD:. is a folder, notes.md is a file",
        ),
        (
            &["HEAD:.", "HEAD~1:."],
            "cannot read HEAD:.: comparing folders at a git revision is not supported yet",
        ),
        (&["HEAD~1:notes.md"], "name both sides"),
    ];
    for (args, message) in cases {
        diff_in(&docs, args)
            .failure()
            .stderr(predicate::str::contains(*message));
    }

    std::fs::write(docs.join("new.md"), "# New\n").unwrap();
    diff_in(&docs, &["new.md"])
        .failure()
        .stderr(predicate::str::contains("new.md does not exist in HEAD"))
        .stderr(predicate::str::contains("birta --diff /dev/null new.md"));
}

#[test]
fn diff_rejects_a_folder_and_a_file_either_way() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    std::fs::write(dir.path().join("notes.md"), "# A\n").unwrap();
    let message = "--diff compares two files or two folders, not a folder and a file: \
                   docs is a folder, notes.md is a file";
    for args in [["docs", "notes.md"], ["notes.md", "docs"]] {
        diff_in(dir.path(), &args)
            .failure()
            .stderr(predicate::str::contains(message))
            .stderr(predicate::str::contains("serving").not());
    }
}

#[test]
fn diff_rejects_the_same_folder_twice() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    diff_in(dir.path(), &["docs", "./docs/"])
        .failure()
        .stderr(predicate::str::contains("both sides are the same folder: "))
        .stderr(predicate::str::contains("serving").not());
}

#[test]
fn diff_with_one_folder_asks_for_both_sides() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    diff_in(dir.path(), &["docs"])
        .failure()
        .stderr(predicate::str::contains(
            "--diff with one argument takes a file; to compare folders, name both: \
         birta --diff OLD NEW",
        ));
}

#[test]
fn diff_outside_a_repo_says_so() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.md"), "# A\n").unwrap();
    diff_in(dir.path(), &["HEAD:notes.md", "notes.md"])
        .failure()
        .stderr(predicate::str::contains("not in a git repository"));
}

#[test]
fn diff_with_one_absolute_file_uses_that_files_repository() {
    let repo = git_repo();
    let elsewhere = tempfile::tempdir().unwrap();
    let file = repo.path().join("docs/notes.md");
    diff_in(elsewhere.path(), &[file.to_str().unwrap()])
        .stderr(predicate::str::contains("matches HEAD"))
        .stderr(predicate::str::contains("birta --diff HEAD~1:/"));
}

#[test]
fn diff_in_a_one_commit_repo_suggests_nothing_it_cannot_run() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("notes.md"), "# One\n").unwrap();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "one"]);
    diff_in(dir.path(), &["notes.md"])
        .stderr(predicate::str::contains("the repository's only commit"))
        .stderr(predicate::str::contains("HEAD~1").not());
}

#[test]
fn diff_serves_two_folders() {
    let dir = tempfile::tempdir().unwrap();
    for (side, text) in [("old", "# A\n"), ("new", "# B\n")] {
        std::fs::create_dir(dir.path().join(side)).unwrap();
        std::fs::write(dir.path().join(side).join("notes.md"), text).unwrap();
    }
    diff_in(dir.path(), &["old/", "new/"]).stderr(predicate::str::contains(
        "birta: serving old \u{2194} new at http://",
    ));
}
