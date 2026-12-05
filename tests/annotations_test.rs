use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use birta::annotations::{Kind, Request, Store};
use birta::write::rev_of;
use birta_core::locate::Selection;
use birta_core::render::RenderOptions;
use predicates::prelude::*;

const NOTE: &str = "# Title\n\nThe quick brown fox jumps over the lazy dog.\n";

struct Env {
    _tmp: tempfile::TempDir,
    home: PathBuf,
    state: PathBuf,
    note: PathBuf,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (home, state, notes) = (root.join("home"), root.join("state"), root.join("notes"));
        for dir in [&home, &state, &notes] {
            std::fs::create_dir(dir).unwrap();
        }
        let note = notes.join("note.md");
        std::fs::write(&note, NOTE).unwrap();
        Env {
            _tmp: tmp,
            home,
            state,
            note,
        }
    }

    fn store(&self) -> Store {
        Store::new(self.state.join("birta/annotations"))
    }

    fn annotate(&self, kind: Kind, quote: &str, comment: &str) -> u64 {
        let source = std::fs::read_to_string(&self.note).unwrap();
        let rev = rev_of(source.as_bytes());
        let request = Request {
            kind,
            comment,
            selection: Selection {
                lines: 3..=3,
                quote,
                prefix: "",
                suffix: "",
            },
            rev: &rev,
        };
        self.store()
            .add(&self.note, &source, &RenderOptions::default(), &request)
            .unwrap()
            .id
    }

    fn birta(&self) -> Command {
        let mut cmd = Command::cargo_bin("birta").unwrap();
        cmd.env("HOME", &self.home)
            .env("XDG_STATE_HOME", &self.state)
            .current_dir(self.note.parent().unwrap());
        cmd
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let out = self.birta().args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

#[test]
fn json_lists_each_annotation_with_its_anchor() {
    let env = Env::new();
    env.annotate(Kind::Delete, "brown fox", "");
    env.annotate(Kind::Comment, "lazy dog", "say which dog");

    let json = env.json(&["--annotations", "note.md", "--json"]);
    assert_eq!(json["version"], 1);
    assert_eq!(json["path"], env.note.to_str().unwrap());
    assert_eq!(json["exists"], true);
    assert_eq!(json["rev"], rev_of(NOTE.as_bytes()));
    let list = json["annotations"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    let first = &list[0];
    // The documented shape, exactly: a key added or renamed is a contract change
    let keys = |v: &serde_json::Value| {
        let mut keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(
        keys(&json),
        ["annotations", "exists", "path", "rev", "version"]
    );
    assert_eq!(
        keys(first),
        [
            "annotated_rev",
            "approximate",
            "comment",
            "created",
            "id",
            "kind",
            "lines",
            "prefix",
            "quote",
            "range",
            "rendered_quote",
            "status",
            "suffix",
        ]
    );
    assert_eq!(first["id"], 1);
    assert_eq!(first["kind"], "delete");
    assert_eq!(first["comment"], "");
    assert_eq!(first["status"], "anchored");
    assert_eq!(first["quote"], "brown fox");
    assert_eq!(first["prefix"], "# Title\n\nThe quick ");
    assert_eq!(first["suffix"], " jumps over the lazy dog.\n");
    assert_eq!(first["rendered_quote"], "brown fox");
    assert_eq!(first["approximate"], serde_json::Value::Null);
    assert_eq!(first["annotated_rev"], rev_of(NOTE.as_bytes()));
    assert_eq!(first["lines"], serde_json::json!({"start": 3, "end": 3}));
    let range = &first["range"];
    let (start, end) = (
        range["start"].as_u64().unwrap() as usize,
        range["end"].as_u64().unwrap() as usize,
    );
    assert_eq!(&NOTE[start..end], "brown fox");
    assert_eq!(list[1]["kind"], "comment");
    assert_eq!(list[1]["comment"], "say which dog");
    assert!(first["created"].as_u64().unwrap() > 0);
}

#[test]
fn json_reanchors_against_the_file_as_it_is_now() {
    let env = Env::new();
    env.annotate(Kind::Delete, "brown fox", "");
    env.annotate(Kind::Comment, "lazy dog", "say which dog");
    let edited = format!("Intro.\n\n{}", NOTE.replace("lazy dog", "sleepy cat"));
    std::fs::write(&env.note, &edited).unwrap();

    let json = env.json(&["--annotations", "note.md", "--json"]);
    let list = json["annotations"].as_array().unwrap();
    assert_eq!(list[0]["status"], "moved");
    assert_eq!(list[0]["lines"], serde_json::json!({"start": 5, "end": 5}));
    let start = list[0]["range"]["start"].as_u64().unwrap() as usize;
    assert_eq!(&edited[start..start + "brown fox".len()], "brown fox");
    assert_eq!(list[1]["status"], "orphaned");
    assert_eq!(list[1]["range"], serde_json::Value::Null);
}

#[test]
fn a_deleted_note_still_lists_and_clears() {
    let env = Env::new();
    env.annotate(Kind::Comment, "fox", "why a fox");
    std::fs::remove_file(&env.note).unwrap();
    let json = env.json(&["--annotations", "note.md", "--json"]);
    assert_eq!(json["exists"], false);
    assert_eq!(json["rev"], serde_json::Value::Null);
    assert_eq!(json["annotations"][0]["status"], "orphaned");
    env.birta()
        .args(["--annotations", "note.md", "--clear"])
        .assert()
        .success()
        .stderr(predicate::str::contains("cleared #1"));
}

#[test]
fn text_lists_one_line_per_annotation() {
    let env = Env::new();
    env.annotate(Kind::Delete, "brown fox", "");
    env.annotate(Kind::Comment, "lazy dog", "say \x1b[31mwhich\ndog");
    env.birta()
        .args(["--annotations", "note.md"])
        .assert()
        .success()
        .stdout(
            "#1 [delete] L3 \"brown fox\"\n\
             #2 [comment] L3 \"lazy dog\" → \"say \\u{1b}[31mwhich\\ndog\"\n",
        );
}

#[test]
fn file_may_follow_the_flag_or_stand_alone() {
    let env = Env::new();
    env.annotate(Kind::Comment, "fox", "why");
    for args in [
        vec!["--annotations", "note.md"],
        vec!["note.md", "--annotations"],
        vec!["--annotations=note.md"],
    ] {
        env.birta()
            .args(&args)
            .assert()
            .success()
            .stdout(predicate::str::starts_with("#1 [comment] L3"));
    }
}

#[test]
fn without_a_file_lists_every_annotated_file() {
    let env = Env::new();
    env.annotate(Kind::Comment, "fox", "why");
    env.annotate(Kind::Comment, "dog", "why");
    env.birta()
        .arg("--annotations")
        .assert()
        .success()
        .stdout(format!("   2  {}\n", env.note.display()));
    let json = env.json(&["--annotations", "--json"]);
    assert_eq!(
        json,
        serde_json::json!({
            "version": 1,
            "files": [{"path": env.note.to_str().unwrap(), "count": 2, "exists": true}]
        })
    );
}

#[test]
fn clear_by_id_then_all() {
    let env = Env::new();
    for quote in ["brown", "fox", "dog"] {
        env.annotate(Kind::Comment, quote, "why");
    }
    env.birta()
        .args(["--annotations", "note.md", "--clear=1,#3,9"])
        .assert()
        .success()
        .stderr(predicate::str::contains("cleared #1, #3"))
        .stderr(predicate::str::contains("no annotation #9"))
        .stdout(predicate::str::starts_with("#2 [comment]"));

    let json = env.json(&["--annotations", "note.md", "--clear", "--json"]);
    assert_eq!(json["annotations"], serde_json::json!([]));
    // A cleared file is not listed
    let json = env.json(&["--annotations", "--json"]);
    assert_eq!(json["files"], serde_json::json!([]));
}

#[test]
fn clear_needs_a_file_and_valid_ids() {
    let env = Env::new();
    env.birta()
        .args(["--annotations", "--clear"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--clear needs a FILE"));
    env.birta()
        .args(["--annotations", "note.md", "--clear=x"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not an annotation id"));
    env.birta().args(["--clear", "note.md"]).assert().failure();
    env.birta().args(["--json", "note.md"]).assert().failure();
}

/// Every file under `dir`, with its content.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

#[test]
fn nothing_is_written_outside_the_state_directory() {
    let env = Env::new();
    env.annotate(Kind::Comment, "fox", "why");
    let root = env.home.parent().unwrap();
    let state = env.state.join("birta/annotations");
    let outside = |snap: BTreeMap<PathBuf, Vec<u8>>| {
        snap.into_iter()
            .filter(|(p, _)| !p.starts_with(&state))
            .collect::<BTreeMap<_, _>>()
    };
    let before = outside(snapshot(root));
    for args in [
        vec!["--annotations"],
        vec!["--annotations", "note.md", "--json"],
        vec!["--annotations", "note.md", "--clear=1"],
        vec!["--annotations", "note.md", "--clear"],
    ] {
        env.birta().args(&args).assert().success();
    }
    assert_eq!(outside(snapshot(root)), before);
}

#[test]
fn without_xdg_state_home_state_goes_under_home() {
    let env = Env::new();
    for xdg in [None, Some("relative/state")] {
        let mut cmd = env.birta();
        match xdg {
            Some(xdg) => cmd.env("XDG_STATE_HOME", xdg),
            None => cmd.env_remove("XDG_STATE_HOME"),
        };
        // A FILE never annotated makes nothing; listing and clearing it must not either
        cmd.args(["--annotations", "note.md", "--clear"])
            .assert()
            .success();
    }
    assert!(snapshot(&env.home).is_empty());

    let home_store = Store::new(env.home.join(".local/state/birta/annotations"));
    let source = NOTE;
    let rev = rev_of(source.as_bytes());
    let request = Request {
        kind: Kind::Comment,
        comment: "why",
        selection: Selection {
            lines: 3..=3,
            quote: "fox",
            prefix: "",
            suffix: "",
        },
        rev: &rev,
    };
    home_store
        .add(&env.note, source, &RenderOptions::default(), &request)
        .unwrap();
    env.birta()
        .env_remove("XDG_STATE_HOME")
        .args(["--annotations", "note.md"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("#1 [comment] L3"));
    env.birta()
        .env("XDG_STATE_HOME", "relative/state")
        .args(["--annotations", "note.md"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("#1 [comment] L3"));
}
