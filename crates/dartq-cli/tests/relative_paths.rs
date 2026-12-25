//! Every face that takes a file resolves it the way the file system
//! does — against the working directory — however the path is spelled:
//! absolute, relative from the package, a bare name in its own folder,
//! `./`, `../`, or through a linked folder. The answer is the same set
//! each time; only the caller's spelling of the file differs.
//!
//! The faces that need an engine (the fix face's semantic rows, `impact`,
//! `compat`, `rename`) take the SDK from `DART_SDK`; without it they are
//! skipped and the fix face is held to its lint rows alone.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, text).expect("write");
}

/// A package with an options file one folder above its sources, a
/// sibling folder to climb from, and a link to the package folder.
fn package() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tmp");
    let base = std::fs::canonicalize(dir.path()).expect("real");
    let root = base.join("p");
    write(
        &root.join("pubspec.yaml"),
        "name: p\nenvironment:\n  sdk: ^3.5.0\n",
    );
    write(
        &root.join(".dart_tool/package_config.json"),
        r#"{"configVersion":2,"packages":[{"name":"p","rootUri":"../","packageUri":"lib/","languageVersion":"3.5"}]}"#,
    );
    write(
        &root.join("analysis_options.yaml"),
        "linter:\n  rules:\n    - prefer_final_locals\n",
    );
    write(
        &root.join("lib/a.dart"),
        "import 'dart:async';\nvoid f() { int x = 1; }\n",
    );
    write(
        &root.join("lib/b.dart"),
        "import 'a.dart';\nvoid g() => f();\n",
    );
    std::fs::create_dir_all(root.join("tool")).expect("dir");
    std::os::unix::fs::symlink(&root, base.join("link")).expect("link");
    (dir, root)
}

/// `dartq ARGS` in `cwd`: exit code and stdout.
fn dartq(cwd: &Path, args: &[&str]) -> (i32, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dartq"));
    command.args(args).current_dir(cwd).env("DARTQ_IDE", "0");
    let out = command.output().expect("dartq");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8(out.stdout).expect("utf-8"),
    )
}

/// The places and spellings a face's file argument takes, from the
/// package root `root`: `(cwd, path)`, every one naming `lib/a.dart`.
fn spellings(root: &Path) -> Vec<(PathBuf, String)> {
    let link = root.parent().expect("base").join("link");
    vec![
        (
            root.to_path_buf(),
            root.join("lib/a.dart").display().to_string(),
        ),
        (root.to_path_buf(), "lib/a.dart".into()),
        (root.to_path_buf(), "./lib/a.dart".into()),
        (root.join("lib"), "a.dart".into()),
        (root.join("lib"), "./a.dart".into()),
        (root.join("tool"), "../lib/a.dart".into()),
        (
            root.to_path_buf(),
            link.join("lib/a.dart").display().to_string(),
        ),
        (link.join("lib"), "a.dart".into()),
    ]
}

/// A fix document with each set's file spelled by its name alone: the
/// caller's spelling is the one thing that may differ.
fn named(document: &str) -> String {
    document
        .lines()
        .map(|line| {
            let Some(rest) = line.strip_prefix("{file:") else {
                return line.to_owned();
            };
            let (file, tail) = rest.split_once(' ').expect("a set");
            let name = Path::new(file).file_name().expect("a name");
            format!("{{file:{} {tail}", name.display())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The fix face's sets for one file are the same however its path is
/// spelled: the options file above the sources governs a bare name in
/// its own folder (`prefer_final_locals` fires) and, with an SDK, the
/// semantic pass runs for it (`unused_import` is removed). A set keeps
/// the caller's spelling; the options file's set is spelled relative to
/// the working directory for a relative target.
#[test]
fn fix_answers_one_set_for_every_spelling() {
    let (_dir, root) = package();
    let sdk = std::env::var_os("DART_SDK").is_some();
    let mut answers = Vec::new();
    for (cwd, path) in spellings(&root) {
        let (code, out) = dartq(&cwd, &["fix", "--dry-run", &path]);
        assert_eq!(code, 0, "{path} from {}: {out}", cwd.display());
        assert!(
            out.starts_with(&format!("{{file:{path} ")),
            "{path}: the caller's spelling: {out}"
        );
        assert!(
            out.contains("text:\"final \""),
            "{path}: the lint row: {out}"
        );
        if sdk {
            assert!(
                out.contains("src:builtin-semantic"),
                "{path}: the semantic rows: {out}"
            );
        }
        answers.push((path, named(&out)));
    }
    for (path, answer) in &answers[1..] {
        assert_eq!(answer, &answers[0].1, "{path}");
    }
    let (_, out) = dartq(&root.join("lib"), &["fix", "--dry-run", "a.dart"]);
    assert!(out.contains("{file:../analysis_options.yaml "), "{out}");
}

/// A face's arguments for a file and the package directory.
type Face<'a> = &'a dyn Fn(&str, &str) -> Vec<String>;

/// `impact`, `compat` and `rename` take the file from the working
/// directory too, or — naming nothing there — from their package
/// directory argument.
#[test]
fn file_and_package_faces_answer_one_report_for_every_spelling() {
    let Some(sdk) = std::env::var_os("DART_SDK") else {
        eprintln!("skipped: no DART_SDK");
        return;
    };
    let sdk = PathBuf::from(sdk);
    let (_dir, root) = package();
    let base = root.parent().expect("base").to_path_buf();
    // The absolute path, a bare name, a climb and a linked folder; then a
    // path spelled from the package the directory argument names.
    let mut cases: Vec<(PathBuf, String)> = spellings(&root)
        .into_iter()
        .enumerate()
        .filter(|(at, _)| [0, 3, 5, 7].contains(at))
        .map(|(_, case)| case)
        .collect();
    cases.push((base.clone(), "lib/a.dart".into()));
    let sdk = sdk.display().to_string();
    let faces: [Face<'_>; 3] = [
        &|path, dir| {
            vec![
                "impact".into(),
                path.into(),
                dir.into(),
                "--sdk".into(),
                sdk.clone(),
            ]
        },
        &|path, dir| {
            vec![
                "compat".into(),
                path.into(),
                dir.into(),
                "--sdk-root".into(),
                sdk.clone(),
            ]
        },
        &|path, dir| {
            vec![
                "rename".into(),
                format!("{path}:2:6"),
                "--new-name".into(),
                "h".into(),
                dir.into(),
                "--sdk".into(),
                sdk.clone(),
            ]
        },
    ];
    for face in faces {
        let mut answers = Vec::new();
        for (cwd, path) in &cases {
            // The package directory, spelled from `cwd`.
            let dir = if *cwd == base {
                "p"
            } else if cwd.ends_with("p") {
                "."
            } else {
                ".."
            };
            let args = face(path, dir);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let (code, out) = dartq(cwd, &args);
            assert_eq!(code, 0, "{args:?} from {}: {out}", cwd.display());
            answers.push((args.join(" "), out));
        }
        for (args, answer) in &answers[1..] {
            assert_eq!(answer, &answers[0].1, "{args}");
        }
    }
}

/// A relative file that names one file from the working directory and
/// another from the package directory argument is refused at the usage
/// tier, the message naming both — never silently the working
/// directory's. `impact` and `compat` need an SDK to get that far.
#[test]
fn a_file_named_from_both_directories_is_ambiguous() {
    let (_dir, root) = package();
    let base = root.parent().expect("base").to_path_buf();
    write(&base.join("lib/a.dart"), "void stray() {}\n");
    let sdk = std::env::var("DART_SDK").ok();
    let mut faces: Vec<Vec<String>> = vec![vec![
        "rename".into(),
        "lib/a.dart:2:6".into(),
        "--new-name".into(),
        "h".into(),
        "p".into(),
    ]];
    if let Some(sdk) = &sdk {
        faces.push(vec![
            "impact".into(),
            "lib/a.dart".into(),
            "p".into(),
            "--sdk".into(),
            sdk.clone(),
        ]);
        faces.push(vec![
            "compat".into(),
            "lib/a.dart".into(),
            "p".into(),
            "--sdk-root".into(),
            sdk.clone(),
        ]);
    }
    for args in faces {
        let out = Command::new(env!("CARGO_BIN_EXE_dartq"))
            .args(&args)
            .current_dir(&base)
            .env("DARTQ_IDE", "0")
            .output()
            .expect("dartq");
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(64), "{args:?}: {err}");
        for candidate in [base.join("lib/a.dart"), root.join("lib/a.dart")] {
            assert!(
                err.contains(&candidate.display().to_string()),
                "{args:?} names {}: {err}",
                candidate.display()
            );
        }
    }
}
