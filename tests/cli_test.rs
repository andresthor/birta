use assert_cmd::Command;
use predicates::prelude::*;

/// `birta` with HOME at `home`, so the developer's own config and themes stay out
fn birta(home: &std::path::Path) -> Command {
    let mut cmd = Command::cargo_bin("birta").unwrap();
    cmd.env("HOME", home)
        .env("XDG_STATE_HOME", home.join(".local/state"));
    cmd
}

#[test]
fn nonexistent_file_exits_with_error() {
    let home = tempfile::tempdir().unwrap();
    birta(home.path())
        .arg("nonexistent.md")
        .assert()
        .failure()
        .stderr(predicate::str::contains("file not found"));
}

#[test]
fn help_flag_exits_successfully() {
    let home = tempfile::tempdir().unwrap();
    birta(home.path()).arg("--help").assert().success();
}

#[test]
fn version_flag_shows_version() {
    let home = tempfile::tempdir().unwrap();
    birta(home.path())
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("birta"));
}

#[test]
fn diff_needs_a_file() {
    let home = tempfile::tempdir().unwrap();
    birta(home.path())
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
    birta(dir.path())
        .arg("--diff")
        .arg(dir.path().join("missing.md"))
        .arg(&new)
        .assert()
        .failure()
        .stderr(predicate::str::contains("file not found"));
}

#[test]
fn diff_rejects_a_third_file() {
    let home = tempfile::tempdir().unwrap();
    birta(home.path())
        .args(["--diff", "a.md", "b.md", "file.md"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));
}

#[test]
fn diff_layout_requires_diff() {
    let home = tempfile::tempdir().unwrap();
    birta(home.path())
        .args(["--diff-layout", "split", "file.md"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--diff-layout needs --diff"));
}

#[test]
fn diff_rejects_a_second_diff_flag() {
    let home = tempfile::tempdir().unwrap();
    birta(home.path())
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
    birta(dir.path())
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
fn diff_in(dir: &std::path::Path, args: &[&str]) -> assert_cmd::assert::Assert {
    birta(dir)
        .current_dir(dir)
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
fn diff_with_one_folder_outside_a_repo_says_so() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("docs")).unwrap();
    diff_in(dir.path(), &["docs"])
        .failure()
        .stderr(predicate::str::contains(
            "cannot read HEAD:docs: no such file, and not in a git repository",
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

/// Runs git in `dir` with no user or system config.
fn git_in(dir: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

#[test]
fn diff_compares_a_folder_at_a_revision() {
    let repo = git_repo();
    diff_in(repo.path(), &["HEAD~1:docs", "docs"])
        .stderr(predicate::str::contains(
            "serving HEAD~1:docs \u{2194} docs",
        ))
        .stderr(predicate::str::contains(
            "compared 1 markdown files: 0 added, 0 removed, 1 changed, 0 unchanged",
        ));
}

#[test]
fn diff_compares_two_folders_at_revisions_from_a_subfolder() {
    let repo = git_repo();
    diff_in(&repo.path().join("docs"), &["HEAD~1:.", "HEAD:."])
        .stderr(predicate::str::contains("serving HEAD~1:. \u{2194} HEAD:."))
        .stderr(predicate::str::contains("1 changed"));
}

#[test]
fn diff_with_one_folder_compares_with_head() {
    let repo = git_repo();
    let docs = repo.path().join("docs");
    std::fs::write(docs.join("kept.md"), "# Kept\n").unwrap();
    git_in(repo.path(), &["add", "docs/kept.md"]);
    git_in(repo.path(), &["commit", "-qm", "kept"]);
    std::fs::write(docs.join(".gitignore"), "kept.md\nscratch.md\n").unwrap();
    std::fs::write(docs.join("scratch.md"), "# Ignored\n").unwrap();
    std::fs::write(docs.join("new.md"), "# Untracked\n").unwrap();
    std::fs::write(docs.join("notes.md"), "# Three\n").unwrap();
    diff_in(repo.path(), &["docs"])
        .stderr(predicate::str::contains("serving HEAD:docs \u{2194} docs"))
        .stderr(predicate::str::contains(
            "compared 3 markdown files: 1 added, 0 removed, 1 changed, 1 unchanged",
        ));
}

#[test]
fn diff_with_one_clean_folder_says_so() {
    let repo = git_repo();
    diff_in(repo.path(), &["docs"]).stderr(predicate::str::contains(
        "No differences: docs matches HEAD. To see what the last commit changed, run: \
             birta --diff HEAD~1:docs docs",
    ));
}

#[test]
fn diff_reports_folder_errors() {
    let repo = git_repo();
    std::fs::create_dir(repo.path().join("fresh")).unwrap();
    std::fs::write(repo.path().join("fresh/a.md"), "# A\n").unwrap();
    let cases: &[(&[&str], &str)] = &[
        (
            &["fresh"],
            "cannot read HEAD:fresh: fresh does not exist in HEAD; for a new folder, \
             compare with an empty one: birta --diff /dev/null fresh",
        ),
        (
            &["HEAD:missing", "docs"],
            "cannot read HEAD:missing: missing does not exist in HEAD",
        ),
        (
            &["HEAD~9:docs", "docs"],
            "cannot read HEAD~9:docs: no such file, and HEAD~9 is not a known revision",
        ),
        (
            &["HEAD:docs", "docs/notes.md"],
            "not a folder and a file: HEAD:docs is a folder, docs/notes.md is a file",
        ),
        (
            &["HEAD:docs/notes.md", "docs"],
            "not a folder and a file: docs is a folder, HEAD:docs/notes.md is a file",
        ),
    ];
    for (args, message) in cases {
        diff_in(repo.path(), args)
            .failure()
            .stderr(predicate::str::contains(*message))
            .stderr(predicate::str::contains("serving").not());
    }
}

/// Runs git in `dir` on `input`, with no user or system config, and returns its output.
fn git_output(dir: &std::path::Path, args: &[&str], input: &[u8]) -> String {
    use std::io::Write;
    let mut child = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn diff_of_a_folder_never_reads_outside_it_for_a_crafted_tree_entry() {
    let repo = git_repo();
    // No leading dot, which the check for hidden folders would catch on its own
    let outside = tempfile::Builder::new()
        .prefix("outside")
        .tempdir()
        .unwrap();
    let secret = outside.path().join("outside.md");
    std::fs::write(&secret, "# Outside\n").unwrap();

    // git accepts a tree entry whose name holds slashes, so `ls-tree` lists an absolute path
    let git = |args: &[&str], input: &[u8]| git_output(repo.path(), args, input);
    let blob = git(&["hash-object", "-w", "--stdin"], b"# Inside\n");
    let notes = git(&["rev-parse", "HEAD:docs/notes.md"], b"");
    let mut docs = Vec::new();
    for (name, id) in [(secret.to_str().unwrap(), &blob), ("notes.md", &notes)] {
        docs.extend_from_slice(format!("100644 {name}\0").as_bytes());
        let id = (0..id.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&id[i..i + 2], 16).unwrap());
        docs.extend(id);
    }
    let docs = git(
        &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
        &docs,
    );
    let root = git(
        &["mktree"],
        format!("040000 tree {docs}\tdocs\n").as_bytes(),
    );
    let args = ["-c", "user.name=t", "-c", "user.email=t@t", "commit-tree"];
    let commit = git(
        &[&args[..], &[root.as_str(), "-m", "crafted"]].concat(),
        b"",
    );
    git(&["update-ref", "refs/heads/crafted", &commit], b"");
    let listed = git(&["ls-tree", "-r", "--name-only", "crafted:docs"], b"");
    assert!(listed.contains(secret.to_str().unwrap()), "{listed}");

    diff_in(repo.path(), &["crafted:docs", "docs"]).stderr(predicate::str::contains(
        "compared 1 markdown files: 0 added, 0 removed, 0 changed, 1 unchanged",
    ));
}

#[test]
fn diff_of_a_folder_with_crlf_checkout_shows_no_line_ending_noise() {
    let repo = git_repo();
    std::fs::write(repo.path().join(".gitattributes"), "docs/*.md eol=crlf\n").unwrap();
    std::fs::write(repo.path().join("docs/other.md"), "# Other\n\nline\n").unwrap();
    git_in(repo.path(), &["add", "."]);
    git_in(repo.path(), &["commit", "-qm", "crlf"]);
    for name in ["notes.md", "other.md"] {
        std::fs::remove_file(repo.path().join("docs").join(name)).unwrap();
    }
    git_in(repo.path(), &["checkout", "--", "docs"]);
    let on_disk = std::fs::read(repo.path().join("docs/other.md")).unwrap();
    assert_eq!(on_disk, b"# Other\r\n\r\nline\r\n");
    diff_in(repo.path(), &["docs"])
        .stderr(predicate::str::contains(
            "compared 2 markdown files: 0 added, 0 removed, 0 changed, 2 unchanged",
        ))
        .stderr(predicate::str::contains("docs matches HEAD"));
}

#[test]
fn a_secret_shaped_file_is_refused_at_startup() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();
    // A harmless name that resolves to a secret is judged by its target
    std::os::unix::fs::symlink(dir.path().join(".env.md"), dir.path().join("notes.md")).unwrap();
    for name in [".env.md", "id_rsa", ".git/notes.md", "notes.md"] {
        let file = dir.path().join(name);
        if !file.is_symlink() {
            std::fs::write(&file, "# x\n").unwrap();
        }
        birta(home.path())
            .args(["--no-open", "--static"])
            .arg(&file)
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "refusing to serve a secret-shaped path",
            ));
    }
}

#[test]
fn a_binary_file_is_refused_at_startup() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("photo.png");
    std::fs::write(&file, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR").unwrap();
    birta(home.path())
        .args(["--no-open", "--port", "0"])
        .arg(&file)
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .failure()
        .stderr(predicate::str::contains("is not a markdown or text file"));
}

#[test]
fn a_folder_is_refused_with_a_hint() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    birta(home.path())
        .args(["--no-open"])
        .arg(dir.path())
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "is a folder; open a file inside it",
        ));
}
