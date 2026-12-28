use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::*;

const SETTINGS: &str = "// user settings\n{\n  \"editor.fontSize\": 14, // big\n  /* keep */\n  \"files.autoSave\": \"afterDelay\"\n}\n";
const VMOPTIONS: &str = "-Xmx4096m\n-Dsome.flag=1\n";

fn ok(_: &str) -> Result<(), String> {
    Ok(())
}

fn yaml_ok(text: &str) -> Result<(), String> {
    serde_yaml::from_str::<serde_yaml::Value>(text)
        .map(drop)
        .map_err(|error| error.to_string())
}

/// A temporary home with an executable `dartq` to point at.
struct Home {
    dir: tempfile::TempDir,
    dartq: PathBuf,
}

impl Home {
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tmp");
        let dartq = dir.path().join("bin").join("dartq");
        fs::create_dir_all(dartq.parent().expect("parent")).expect("bin");
        fs::write(&dartq, "").expect("dartq");
        fs::set_permissions(&dartq, fs::Permissions::from_mode(0o755)).expect("chmod");
        // The home under test is a subdirectory, so `bin` is outside it.
        fs::create_dir_all(dir.path().join("home")).expect("home");
        Self { dir, dartq }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn put(&self, relative: &str, text: &str) -> PathBuf {
        let path = self.path().join(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("dir");
        fs::write(&path, text).expect("write");
        path
    }

    fn dir(&self, relative: &str) {
        fs::create_dir_all(self.path().join(relative)).expect("dir");
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path().join(relative)).expect("read")
    }

    fn machine(&self, os: Os) -> Machine {
        Machine::new(&self.path(), os)
    }

    fn enable(&self, os: Os, force: bool, dry_run: bool) -> Result<Report, String> {
        enable(&self.machine(os), &self.dartq, force, dry_run, &yaml_ok)
    }

    fn disable(&self, os: Os, purge: bool) -> Report {
        disable(&self.machine(os), purge)
    }

    /// Every file under the home with its bytes.
    fn tree(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).expect("dir").flatten() {
                let path = entry.path();
                let relative = path.strip_prefix(root).expect("under root").to_path_buf();
                if path.is_dir() {
                    out.insert(
                        PathBuf::from(format!("{}/", relative.display())),
                        Vec::new(),
                    );
                    walk(&path, root, out);
                } else {
                    out.insert(relative, fs::read(&path).expect("read"));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.path(), &self.path(), &mut out);
        out
    }
}

const MAC_CODE: &str = "Library/Application Support/Code/User";
const MAC_IDEA: &str = "Library/Application Support/JetBrains/IntelliJIdea2026.1";

/// A home with VS Code (settings, Dart-Code), Cursor (no settings yet,
/// Dart-Code), Code - Insiders (no Dart-Code), IDEA with the Dart plugin
/// and a vmoptions file, WebStorm without the plugin and Android Studio
/// with only the Flutter plugin.
fn machine() -> Home {
    let home = Home::new();
    home.put(&format!("{MAC_CODE}/settings.json"), SETTINGS);
    home.dir(".vscode/extensions/dart-code.dart-code-3.149.0");
    home.dir("Library/Application Support/Cursor/User");
    home.dir(".cursor/extensions/dart-code.dart-code-3.136.1-universal");
    home.dir("Library/Application Support/Code - Insiders/User");
    home.dir(".vscode-insiders/extensions/ms-python.python-1.0");
    home.dir(&format!("{MAC_IDEA}/plugins/Dart"));
    home.put(&format!("{MAC_IDEA}/idea.vmoptions"), VMOPTIONS);
    home.dir("Library/Application Support/JetBrains/WebStorm2025.1/plugins/other");
    home.dir("Library/Application Support/JetBrains/Toolbox");
    home.dir("Library/Application Support/Google/AndroidStudio2025.1/plugins/flutter-intellij");
    home
}

fn trampoline(home: &Home) -> String {
    home.path()
        .join(".dartq/ide/trampoline.dart")
        .to_string_lossy()
        .into_owned()
}

fn lines(report: &Report) -> String {
    report.lines.join("\n")
}

#[test]
fn enable_configures_every_ide_and_disable_restores_every_byte() {
    let home = machine();
    let before = home.tree();
    let report = home.enable(Os::Mac, false, false).expect("enables");
    assert!(!report.failed, "{}", lines(&report));
    let text = lines(&report);
    for expected in [
        "Code: configured (the Dart extension restarts its analysis server by itself)",
        "Cursor: configured",
        "Code - Insiders: skipped: the Dart extension is not installed in ~/.vscode-insiders/extensions",
        "IntelliJIdea2026.1: configured; restart IntelliJIdea2026.1 once",
        "AndroidStudio2025.1: configured; restart AndroidStudio2025.1 once (no Dart plugin found",
        "WebStorm2025.1: configured; restart WebStorm2025.1 once (no Dart plugin found",
        "config: set ide.enabled: true",
        "next: restart IntelliJIdea2026.1, WebStorm2025.1, AndroidStudio2025.1 once",
    ] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    assert!(!text.contains("Toolbox"), "{text}");

    let path = trampoline(&home);
    let settings = home.read(&format!("{MAC_CODE}/settings.json"));
    assert_eq!(
        settings,
        SETTINGS.replace(
            "\"files.autoSave\": \"afterDelay\"\n",
            &format!("\"files.autoSave\": \"afterDelay\",\n  \"dart.analyzerPath\": \"{path}\"\n")
        ),
        "one key added, comments and the rest kept"
    );
    assert_eq!(
        home.read("Library/Application Support/Cursor/User/settings.json"),
        format!("{{\n  \"dart.analyzerPath\": \"{path}\"\n}}\n")
    );
    assert!(
        !home
            .path()
            .join("Library/Application Support/Code - Insiders/User/settings.json")
            .exists()
    );
    assert_eq!(
        home.read(&format!("{MAC_IDEA}/idea.vmoptions")),
        format!("{VMOPTIONS}-Ddart.server.vm.options={path}\n")
    );
    assert_eq!(
        home.read("Library/Application Support/Google/AndroidStudio2025.1/studio.vmoptions"),
        format!("-Ddart.server.vm.options={path}\n")
    );
    assert_eq!(
        home.read(".dartq/ide/trampoline.dart"),
        super::super::TRAMPOLINE
    );
    assert_eq!(
        home.read(".dartq/ide/dartq"),
        format!("{}\n", home.dartq.display())
    );
    assert_eq!(home.read(".dartq/dartq.yaml"), "ide:\n  enabled: true\n");
    let backups: Vec<String> = fs::read_dir(home.path().join(".dartq/ide/backup"))
        .expect("backups")
        .flatten()
        .map(|entry| fs::read_to_string(entry.path()).expect("read"))
        .collect();
    assert!(backups.contains(&SETTINGS.to_owned()), "settings backup");
    assert!(backups.contains(&VMOPTIONS.to_owned()), "vmoptions backup");
    assert_eq!(backups.len(), 2, "only files that existed are backed up");

    let off = home.disable(Os::Mac, false);
    assert!(!off.failed, "{}", lines(&off));
    assert!(
        lines(&off).contains("next: restart IntelliJIdea2026.1"),
        "{}",
        lines(&off)
    );
    let after = home.tree();
    for (file, bytes) in &before {
        assert_eq!(after.get(file), Some(bytes), "{}", file.display());
    }
    let added: Vec<&PathBuf> = after
        .keys()
        .filter(|file| !before.contains_key(*file))
        .collect();
    assert!(
        added.iter().all(|file| file.starts_with(".dartq")),
        "only dartq's own files remain: {added:?}"
    );
    assert_eq!(home.read(".dartq/dartq.yaml"), "ide:\n  enabled: false\n");
    assert!(!home.path().join(".dartq/ide/state.json").exists());
    assert!(home.path().join(".dartq/ide/trampoline.dart").exists());
}

#[test]
fn enable_twice_changes_nothing_the_second_time() {
    let home = machine();
    home.enable(Os::Mac, false, false).expect("first");
    let once = home.tree();
    let report = home.enable(Os::Mac, false, false).expect("second");
    let text = lines(&report);
    assert!(text.contains("Code: already configured"), "{text}");
    assert!(text.contains("trampoline: up to date"), "{text}");
    assert!(
        text.contains("config: ide.enabled is already true"),
        "{text}"
    );
    // Code - Insiders lacks the Dart extension: its skip line says what
    // to do, so no `next: nothing` follows.
    assert!(text.contains("Code - Insiders: skipped"), "{text}");
    assert!(!text.contains("next: nothing"), "{text}");
    assert_eq!(home.tree(), once);
}

#[test]
fn a_different_analyzer_path_is_kept_unless_forced_and_comes_back() {
    let home = Home::new();
    home.dir(".vscode/extensions/dart-code.dart-code-3.149.0");
    let settings = "{\n  \"dart.analyzerPath\": \"/mine/analyzer.dart\", // keep\n  \"a\": 1\n}\n";
    let file = format!("{MAC_CODE}/settings.json");
    home.put(&file, settings);
    let report = home.enable(Os::Mac, false, false).expect("enables");
    assert!(
        lines(&report).contains(
            "Code: skipped: dart.analyzerPath is already set to \"/mine/analyzer.dart\"; use --force to replace it"
        ),
        "{}",
        lines(&report)
    );
    // The skip line says what to do; no `next: nothing` contradicts it.
    assert!(
        !lines(&report).contains("next: nothing"),
        "{}",
        lines(&report)
    );
    assert_eq!(home.read(&file), settings);

    let report = home.enable(Os::Mac, true, false).expect("forced");
    assert!(lines(&report).contains("Code: configured"));
    let path = trampoline(&home);
    assert_eq!(
        home.read(&file),
        format!("{{\n  \"dart.analyzerPath\": \"{path}\", // keep\n  \"a\": 1\n}}\n")
    );
    home.disable(Os::Mac, false);
    assert_eq!(home.read(&file), settings, "the old value is back");
}

#[test]
fn a_file_edited_since_enable_is_reverted_by_edit_not_restored() {
    let home = machine();
    home.enable(Os::Mac, false, false).expect("enables");
    let file = format!("{MAC_CODE}/settings.json");
    let edited = format!("{}// added later\n", home.read(&file));
    fs::write(home.path().join(&file), &edited).expect("edit");
    let vm = format!("{MAC_IDEA}/idea.vmoptions");
    let vm_edited = format!("-Xms1g\n{}", home.read(&vm));
    fs::write(home.path().join(&vm), &vm_edited).expect("edit");

    let report = home.disable(Os::Mac, false);
    assert!(!report.failed, "{}", lines(&report));
    assert_eq!(
        home.read(&file),
        format!("{SETTINGS}// added later\n"),
        "the key is gone, the user's later edit stays"
    );
    assert_eq!(home.read(&vm), format!("-Xms1g\n{VMOPTIONS}"));
}

#[test]
fn jetbrains_conflicts_are_skipped_with_what_to_do() {
    let home = Home::new();
    home.dir(&format!("{MAC_IDEA}/plugins/Dart"));
    home.put(
        &format!("{MAC_IDEA}/options/ide.general.xml"),
        "<application><component name=\"Registry\"><entry key=\"dart.server.vm.options\" value=\"-Xfoo\"/></component></application>",
    );
    home.dir("Library/Application Support/JetBrains/PyCharm2025.1/plugins/Dart");
    home.put(
        "Library/Application Support/JetBrains/PyCharm2025.1/pycharm.vmoptions",
        "-Ddart.server.vm.options=/other/script.dart\n",
    );
    home.dir("Library/Application Support/JetBrains/Gateway2025.1/plugins/Dart");
    home.dir("Library/Application Support/JetBrains/Fleet2025.1");
    let report = home.enable(Os::Mac, true, false).expect("enables");
    let text = lines(&report);
    assert!(
        text.contains("IntelliJIdea2026.1: skipped: the Registry sets dart.server.vm.options")
            && text.contains("clear it in Help > Find Action > Registry"),
        "{text}"
    );
    assert!(
        text.contains("pycharm.vmoptions already sets -Ddart.server.vm.options=/other/script.dart; remove that line"),
        "{text}"
    );
    assert!(
        text.contains("Gateway2025.1: skipped: an unknown JetBrains product"),
        "{text}"
    );
    assert!(!text.contains("Fleet"), "unknown and without Dart: {text}");
    assert!(!home.path().join(MAC_IDEA).join("idea.vmoptions").exists());
    assert!(!text.contains("next: restart"), "{text}");
}

#[test]
fn a_vm_options_variable_wins_over_every_file() {
    let home = Home::new();
    home.dir(&format!("{MAC_IDEA}/plugins/Dart"));
    let mut machine = home.machine(Os::Mac);
    machine
        .env
        .insert("IDEA_VM_OPTIONS".into(), "/somewhere/idea.vmoptions".into());
    let report = enable(&machine, &home.dartq, false, false, &yaml_ok).expect("enables");
    assert!(
        lines(&report).contains("IntelliJIdea2026.1: skipped: IDEA_VM_OPTIONS is set"),
        "{}",
        lines(&report)
    );
}

#[test]
fn linux_paths_launcher_names_and_xdg() {
    let home = Home::new();
    home.put(".config/Code/User/settings.json", "{}");
    home.dir(".vscode/extensions/dart-code.dart-code-3.149.0");
    home.dir(".config/JetBrains/IntelliJIdea2025.3");
    // Linux keeps plugins under the data home, not the config directory.
    home.dir(".local/share/JetBrains/IntelliJIdea2025.3/Dart");
    home.dir("xdg/Google/AndroidStudio2025.1");
    let mut machine = home.machine(Os::Linux);
    machine.env.insert(
        "XDG_CONFIG_HOME".into(),
        home.path().join("xdg").to_string_lossy().into_owned(),
    );
    machine
        .env
        .insert("XDG_DATA_HOME".into(), "relative/ignored".into());
    // XDG_CONFIG_HOME moves the JetBrains and VS Code configuration alike.
    home.put("xdg/Code/User/settings.json", "{}");
    let report = enable(&machine, &home.dartq, false, false, &yaml_ok).expect("enables");
    assert!(!report.failed, "{}", lines(&report));
    let text = lines(&report);
    assert!(text.contains("AndroidStudio2025.1: configured"), "{text}");
    assert!(
        !text.contains("IntelliJIdea2025.3"),
        "outside XDG_CONFIG_HOME: {text}"
    );
    let path = trampoline(&home);
    assert_eq!(
        home.read("xdg/Code/User/settings.json"),
        format!("{{\n  \"dart.analyzerPath\": \"{path}\"\n}}")
    );
    assert_eq!(home.read(".config/Code/User/settings.json"), "{}");
    assert_eq!(
        home.read("xdg/Google/AndroidStudio2025.1/studio64.vmoptions"),
        format!("-Ddart.server.vm.options={path}\n")
    );

    let plain = home.machine(Os::Linux);
    let report = enable(&plain, &home.dartq, false, false, &yaml_ok).expect("enables");
    assert!(
        lines(&report)
            .contains("IntelliJIdea2025.3: configured; restart IntelliJIdea2025.3 once\n"),
        "the plugin under ~/.local/share counts: {}",
        lines(&report)
    );
    assert_eq!(
        home.read(".config/JetBrains/IntelliJIdea2025.3/idea64.vmoptions"),
        format!("-Ddart.server.vm.options={path}\n")
    );
    assert!(!home.disable(Os::Linux, false).failed);
    assert!(!disable(&machine, false).failed);
    assert!(
        !home
            .path()
            .join(".config/JetBrains/IntelliJIdea2025.3/idea64.vmoptions")
            .exists()
    );
    assert_eq!(home.read("xdg/Code/User/settings.json"), "{}");
}

#[test]
fn an_installation_names_its_file_and_a_file_beside_it_wins() {
    let home = Home::new();
    let info = |selector: &str, vmoptions: &str| {
        format!(
            r#"{{"productVendor":"JetBrains","dataDirectoryName":"{selector}","envVarBaseName":"IDEA",
               "launch":[{{"os":"macOS","vmOptionsFilePath":"../bin/{vmoptions}"}}]}}"#
        )
    };
    // A product the table does not know, named by its product-info.json.
    home.put(
        "Applications/Newide.app/Contents/Resources/product-info.json",
        &info("Newide2026.1", "newide.vmoptions"),
    );
    home.dir("Library/Application Support/JetBrains/Newide2026.1");
    // A Toolbox-style `<install>.vmoptions` beside the app.
    home.put(
        "Applications/IntelliJ IDEA.app/Contents/Resources/product-info.json",
        &info("IntelliJIdea2026.1", "idea.vmoptions"),
    );
    home.put("Applications/IntelliJ IDEA.app.vmoptions", "-Xmx8g\n");
    // Installed but never started: no config directory to put a file in.
    home.put(
        "Applications/Ghost.app/Contents/Resources/product-info.json",
        &info("Ghost2026.1", "ghost.vmoptions"),
    );
    let report = home.enable(Os::Mac, false, false).expect("enables");
    let text = lines(&report);
    assert!(!report.failed, "{text}");
    assert!(!text.contains("Ghost"), "{text}");
    assert!(
        !home
            .path()
            .join("Library/Application Support/JetBrains/Ghost2026.1")
            .exists()
    );
    assert!(text.contains("Newide2026.1: configured"), "{text}");
    let path = trampoline(&home);
    assert_eq!(
        home.read("Library/Application Support/JetBrains/Newide2026.1/newide.vmoptions"),
        format!("-Ddart.server.vm.options={path}\n")
    );
    assert_eq!(
        home.read("Applications/IntelliJ IDEA.app.vmoptions"),
        format!("-Xmx8g\n-Ddart.server.vm.options={path}\n")
    );
    assert!(!home.disable(Os::Mac, false).failed);
    assert_eq!(
        home.read("Applications/IntelliJ IDEA.app.vmoptions"),
        "-Xmx8g\n"
    );
}

#[test]
fn idea_config_path_moves_the_registry_and_the_plugins() {
    let home = Home::new();
    home.put(
        &format!("{MAC_IDEA}/idea.properties"),
        "# moved\nidea.config.path=${user.home}/ideaconfig\n",
    );
    home.dir("ideaconfig/plugins/Dart");
    home.put(
        "ideaconfig/options/ide.general.xml",
        "<entry key=\"dart.server.vm.options\" value=\"x\"/>",
    );
    let report = home.enable(Os::Mac, false, false).expect("enables");
    assert!(
        lines(&report).contains("IntelliJIdea2026.1: skipped: the Registry sets"),
        "{}",
        lines(&report)
    );
}

#[test]
fn a_home_with_whitespace_is_refused_before_anything_is_written() {
    let dir = tempfile::tempdir().expect("tmp");
    let home = dir.path().join("my home");
    fs::create_dir_all(home.join("Library/Application Support/Code/User")).expect("dirs");
    let dartq = Home::new().dartq;
    let error =
        enable(&Machine::new(&home, Os::Mac), &dartq, false, false, &ok).expect_err("refused");
    assert!(error.contains("whitespace"), "{error}");
    assert!(!home.join(".dartq").exists());
}

#[test]
fn a_dartq_that_cannot_run_is_refused() {
    let home = Home::new();
    let plain = home.path().join("dartq");
    fs::write(&plain, "").expect("write");
    for dartq in [
        plain.as_path(),
        Path::new("relative/dartq"),
        home.dir.path(),
    ] {
        let error = enable(&home.machine(Os::Mac), dartq, false, false, &ok).expect_err("refused");
        assert!(error.contains("executable dartq"), "{error}");
    }
}

#[test]
fn dry_run_writes_nothing_and_says_what_it_would_do() {
    let home = machine();
    let before = home.tree();
    let report = home.enable(Os::Mac, false, true).expect("plans");
    let text = lines(&report);
    assert_eq!(report.lines[0], "dry run: nothing is written");
    for expected in [
        "trampoline: would write",
        "Code: would configure",
        "IntelliJIdea2026.1: would configure",
        "config: would set ide.enabled: true",
    ] {
        assert!(text.contains(expected), "{expected}\n{text}");
    }
    assert_eq!(home.tree(), before);
}

#[test]
fn a_settings_file_that_cannot_be_placed_is_left_alone() {
    let home = machine();
    let file = format!("{MAC_CODE}/settings.json");
    fs::write(home.path().join(&file), "{ \"a\": 1 \"b\": 2 }").expect("bad");
    let report = home.enable(Os::Mac, true, false).expect("enables");
    let text = lines(&report);
    assert!(
        text.contains("Code: skipped: cannot edit settings.json safely (")
            && text.contains("add \"dart.analyzerPath\":"),
        "{text}"
    );
    assert_eq!(home.read(&file), "{ \"a\": 1 \"b\": 2 }");
    assert!(
        text.contains("Cursor: configured"),
        "the others go on: {text}"
    );
}

#[test]
fn an_invalid_global_config_refuses_and_writes_nothing() {
    let home = machine();
    home.put(".dartq/dartq.yaml", "ide: {enabled: false}\n");
    let error = home.enable(Os::Mac, false, false).expect_err("flow form");
    assert!(error.contains("not a block mapping"), "{error}");
    home.put(".dartq/dartq.yaml", "memory:\n  max_concurrent: 2\n");
    let before = home.tree();
    let error = enable(&home.machine(Os::Mac), &home.dartq, false, false, &|_| {
        Err("unknown key".into())
    })
    .expect_err("schema");
    assert!(error.contains("unknown key"), "{error}");
    assert_eq!(home.tree(), before);
}

#[test]
fn the_config_keeps_the_rest_of_the_file() {
    let home = machine();
    home.put(
        ".dartq/dartq.yaml",
        "version: 1\nmemory:\n  max_concurrent: 2   # two\n",
    );
    home.enable(Os::Mac, false, false).expect("enables");
    assert_eq!(
        home.read(".dartq/dartq.yaml"),
        "version: 1\nmemory:\n  max_concurrent: 2   # two\nide:\n  enabled: true\n"
    );
    home.disable(Os::Mac, false);
    assert_eq!(
        home.read(".dartq/dartq.yaml"),
        "version: 1\nmemory:\n  max_concurrent: 2   # two\nide:\n  enabled: false\n"
    );
}

#[test]
fn a_symlinked_settings_file_needs_force_and_is_written_through() {
    let home = Home::new();
    home.dir(".vscode/extensions/dart-code.dart-code-3.149.0");
    let real = home.put("dotfiles/settings.json", "{}");
    let user = home.path().join(MAC_CODE);
    fs::create_dir_all(&user).expect("user");
    std::os::unix::fs::symlink(&real, user.join("settings.json")).expect("link");
    let report = home.enable(Os::Mac, false, false).expect("enables");
    assert!(
        lines(&report).contains("is a symlink, likely shared with other machines"),
        "{}",
        lines(&report)
    );
    assert_eq!(fs::read_to_string(&real).expect("read"), "{}");

    home.enable(Os::Mac, true, false).expect("forced");
    assert!(user.join("settings.json").is_symlink(), "still a link");
    assert!(
        fs::read_to_string(&real)
            .expect("read")
            .contains("dart.analyzerPath")
    );
    home.disable(Os::Mac, false);
    assert_eq!(fs::read_to_string(&real).expect("read"), "{}");
}

#[test]
fn a_symlinked_user_directory_counts_as_shared() {
    let home = Home::new();
    home.dir(".vscode/extensions/dart-code.dart-code-3.149.0");
    home.put("dotfiles/User/settings.json", "{}");
    fs::create_dir_all(home.path().join("Library/Application Support/Code")).expect("dir");
    std::os::unix::fs::symlink(
        home.path().join("dotfiles/User"),
        home.path().join(MAC_CODE),
    )
    .expect("link");
    let report = home.enable(Os::Mac, false, false).expect("enables");
    assert!(
        lines(&report).contains("is a symlink"),
        "{}",
        lines(&report)
    );
}

#[test]
fn disable_without_enable_changes_nothing() {
    let home = machine();
    let before = home.tree();
    let report = home.disable(Os::Mac, false);
    assert!(!report.failed, "{}", lines(&report));
    assert!(lines(&report).contains("Code: not configured"));
    assert!(lines(&report).contains("config: ide.enabled is already off"));
    assert!(!lines(&report).contains("next:"), "{}", lines(&report));
    assert_eq!(home.tree(), before);
}

#[test]
fn purge_keeps_the_trampoline_a_running_jetbrains_ide_still_starts() {
    let home = machine();
    home.enable(Os::Mac, false, false).expect("enables");
    let report = home.disable(Os::Mac, true);
    assert!(lines(&report).contains("purge: kept"), "{}", lines(&report));
    assert!(home.path().join(".dartq/ide/trampoline.dart").exists());
    assert_eq!(home.read(&format!("{MAC_CODE}/settings.json")), SETTINGS);
    // Once the IDEs restarted, a second purge has nothing left to revert.
    let report = home.disable(Os::Mac, true);
    assert!(lines(&report).contains("purged"), "{}", lines(&report));
    assert!(!home.path().join(".dartq/ide").exists());
}

#[test]
fn a_second_run_refuses_while_the_first_holds_the_lock() {
    let home = machine();
    let paths = Paths::of(&home.path());
    let held = lock(&paths).expect("first");
    let error = home.enable(Os::Mac, false, false).expect_err("second");
    assert!(error.contains("another `dartq ide enable`"), "{error}");
    let report = home.disable(Os::Mac, false);
    assert!(report.failed && lines(&report).contains("refused"));
    drop(held);
    assert!(home.enable(Os::Mac, false, false).is_ok());
}

/// A process another thread spawns holds a copy of the lock's descriptor
/// until its exec, keeping the lock taken past its drop: a run that
/// follows waits it out instead of refusing.
#[test]
fn a_lock_a_spawned_child_still_holds_is_waited_out() {
    let home = machine();
    let paths = Paths::of(&home.path());
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spawning = std::sync::Arc::clone(&stop);
    let spawner = std::thread::spawn(move || {
        while !spawning.load(std::sync::atomic::Ordering::Relaxed) {
            let _ = std::process::Command::new("true")
                .env("PATH", "/usr/bin:/bin")
                .status();
        }
    });
    let refused = (0..2000).filter(|_| lock(&paths).is_err()).count();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    spawner.join().expect("the spawner");
    assert_eq!(refused, 0);
}

#[test]
fn a_file_changed_after_planning_is_not_overwritten() {
    let home = machine();
    let file = home.path().join(MAC_CODE).join("settings.json");
    let target = Target {
        name: "Code".into(),
        kind: Kind::Vscode,
        file: Some(file.clone()),
        registry: None,
        skip: None,
        dart: Some(true),
        project: None,
    };
    let paths = Paths::of(&home.path());
    let mut state = State::default();
    fs::write(&file, "{\"changed\": 1}").expect("edit");
    let error = apply(
        &paths,
        &target,
        &file,
        "{}",
        None,
        Some(SETTINGS),
        &mut state,
    )
    .expect_err("refused");
    assert!(error.contains("changed while dartq was editing"), "{error}");
    assert_eq!(fs::read_to_string(&file).expect("read"), "{\"changed\": 1}");
    assert!(state.entries.is_empty());
}

#[test]
fn a_record_without_the_write_is_harmless() {
    // `enable` stopped after recording the entry, before the rename.
    let home = machine();
    home.enable(Os::Mac, false, false).expect("enables");
    let file = home.path().join(MAC_CODE).join("settings.json");
    home.disable(Os::Mac, false);
    let paths = Paths::of(&home.path());
    let state = State {
        entries: vec![Entry {
            file: file.clone(),
            kind: Kind::Vscode,
            backup: None,
            written: digest(b"what would have been written"),
            previous: None,
            project: None,
        }],
    };
    state.save(&paths).expect("save");
    let report = home.disable(Os::Mac, false);
    assert!(!report.failed, "{}", lines(&report));
    assert_eq!(fs::read_to_string(&file).expect("read"), SETTINGS);
}

#[test]
fn status_reports_the_wiring_and_the_next_step() {
    let home = machine();
    let find = |lines: &[String], ide: &str| -> serde_json::Value {
        lines
            .iter()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json"))
            .find(|line| line["ide"] == ide)
            .expect(ide)
    };
    let machine = home.machine(Os::Mac);
    let before = status(Some(&machine), &home.path(), None, None);
    let wiring: serde_json::Value = serde_json::from_str(&before[0]).expect("json");
    assert_eq!(wiring["integration"]["trampoline"]["state"], "missing");
    assert_eq!(wiring["integration"]["dartq"]["state"], "missing");
    assert_eq!(find(&before, "Code")["state"], "not configured");
    assert_eq!(find(&before, "Code")["next"], "run `dartq ide enable`");
    assert_eq!(find(&before, "Code - Insiders")["state"], "skipped");
    assert_eq!(find(&before, "WebStorm2025.1")["dart"], false);

    home.enable(Os::Mac, false, false).expect("enables");
    let after = status(Some(&machine), &home.path(), None, None);
    let wiring: serde_json::Value = serde_json::from_str(&after[0]).expect("json");
    assert_eq!(wiring["integration"]["trampoline"]["state"], "ok");
    assert_eq!(wiring["integration"]["dartq"]["state"], "ok");
    assert!(wiring["integration"].get("next").is_none(), "{wiring}");
    assert_eq!(find(&after, "Code")["state"], "configured");
    assert_eq!(find(&after, "IntelliJIdea2026.1")["kind"], "jetbrains");
    assert_eq!(find(&after, "IntelliJIdea2026.1")["dart"], true);

    fs::remove_file(home.path().join(".dartq/ide/trampoline.dart")).expect("rm");
    let broken = status(Some(&machine), &home.path(), None, None);
    let wiring: serde_json::Value = serde_json::from_str(&broken[0]).expect("json");
    assert!(
        wiring["integration"]["next"]
            .as_str()
            .is_some_and(|next| next.contains("missing trampoline")),
        "{wiring}"
    );
}

#[test]
fn the_switch_names_its_source() {
    let paths = Paths::of(Path::new("/h"));
    let on = "ide:\n  enabled: true\n";
    let off = "ide:\n  enabled: false\n";
    let source = |env: Option<&str>, global: Option<&str>, project: Option<&str>| {
        let line = integration(&paths, Some(Os::Mac), env, global, project);
        (
            line["integration"]["enabled"].clone(),
            line["integration"]["source"]
                .as_str()
                .expect("source")
                .to_owned(),
        )
    };
    assert_eq!(source(None, None, None), (false.into(), "default".into()));
    assert_eq!(source(None, Some(on), None), (true.into(), "global".into()));
    assert_eq!(
        source(None, Some(on), Some(off)),
        (false.into(), "project".into())
    );
    assert_eq!(
        source(Some("0"), Some(on), None),
        (false.into(), "env".into())
    );
    assert_eq!(source(Some("1"), None, None), (true.into(), "env".into()));
    assert_eq!(
        source(Some("shadow"), Some(on), None),
        ("shadow".into(), "env".into())
    );
    assert_eq!(
        source(Some("bogus"), Some(on), None),
        (true.into(), "global".into())
    );
}

/// The trampoline needs nothing but the SDK's own libraries.
#[test]
fn the_trampoline_imports_only_dart_libraries() {
    let imports: Vec<&str> = super::super::TRAMPOLINE
        .lines()
        .filter(|line| line.starts_with("import "))
        .collect();
    assert_eq!(
        imports,
        [
            "import 'dart:convert';",
            "import 'dart:ffi';",
            "import 'dart:io';"
        ]
    );
}

/// The trampoline under a real SDK (`DARTQ_TEST_DART`, else `dart` on
/// `PATH`): it becomes the proxy by execv — same pid, the IDE's
/// arguments after `--` — and becomes the stock server when the recorded
/// dartq fails its probe or is gone.
/// `Platform.resolvedExecutable` of `dart`: the VM binary behind any
/// wrapper script.
fn real_dart(dart: &str) -> String {
    let script = "import 'dart:io'; void main() => print(Platform.resolvedExecutable);";
    let dir = tempfile::tempdir().expect("tmp");
    let file = dir.path().join("exe.dart");
    fs::write(&file, script).expect("script");
    let output = std::process::Command::new(dart)
        .arg(&file)
        .output()
        .expect("runs");
    String::from_utf8(output.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

#[test]
#[ignore = "runs a Dart SDK"]
fn the_trampoline_execs_the_proxy_or_the_stock_server() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;

    let dart = real_dart(&std::env::var("DARTQ_TEST_DART").unwrap_or_else(|_| "dart".into()));
    let dir = tempfile::tempdir().expect("tmp");
    let trampoline = dir.path().join("trampoline.dart");
    fs::write(&trampoline, super::super::TRAMPOLINE).expect("trampoline");
    let fake = dir.path().join("fake-dartq");
    let probe = dir.path().join("probe-code");
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\nif [ \"$3\" = --check ]; then exit $(cat {}); fi\necho \"proxy $$ $*\"\n",
            probe.display()
        ),
    )
    .expect("fake");
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).expect("chmod");
    // The trampoline finds dartq through `$HOME/.dartq/ide/dartq`.
    let home = dir.path().join("home");
    fs::create_dir_all(home.join(".dartq/ide")).expect("home");
    fs::write(
        home.join(".dartq/ide/dartq"),
        format!("{}\n", fake.display()),
    )
    .expect("record");
    let run = || {
        let output = Command::new("/bin/sh")
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .arg("-c")
            .arg(format!(
                "echo \"shell $$\"; exec {dart} {} --lsp --client-id=VS-Code",
                trampoline.display()
            ))
            .output()
            .expect("runs");
        String::from_utf8(output.stdout).expect("utf8")
    };

    fs::write(&probe, "0").expect("probe");
    let out = run();
    let mut lines = out.lines();
    let shell = lines
        .next()
        .expect("shell line")
        .trim_start_matches("shell ");
    let proxy = lines.next().expect("proxy line");
    // The shell exec'd dart and dart exec'd the proxy: one process.
    assert_eq!(
        proxy,
        format!("proxy {shell} ide proxy --contract 1 --dart {dart} -- --lsp --client-id=VS-Code"),
        "{out}"
    );

    // A failed probe: the stock server, which answers `--help` on stdout.
    fs::write(&probe, "64").expect("probe");
    let output = Command::new(&dart)
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .arg(&trampoline)
        .args(["--lsp", "--help"])
        .output()
        .expect("runs");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("--protocol"), "{text}");
}

const REPO_SETTINGS: &str = "{\n  \"dart.analyzerPath\": \"script/ide/proxy.dill\",\n  \"dart.analysisExcludedFolders\": [\"build\"]\n}\n";

#[test]
fn a_project_points_its_workspace_settings_at_its_own_trampoline() {
    let home = Home::new();
    let repo = home.path().join("repo");
    home.put("repo/.vscode/settings.json", REPO_SETTINGS);
    let relative = Path::new(PROJECT_TRAMPOLINE);
    let enable = |force| enable_project(&home.path(), &repo, relative, force, false, &yaml_ok);

    let report = enable(false).expect("enables");
    let text = lines(&report);
    assert!(
        text.contains(".vscode/settings.json: skipped: dart.analyzerPath is already set to \"script/ide/proxy.dill\""),
        "{text}"
    );
    assert!(
        text.contains("note: JetBrains IDEs have no project-level entry"),
        "{text}"
    );
    assert_eq!(home.read("repo/.vscode/settings.json"), REPO_SETTINGS);
    let line = workspace_line(&repo, &home.path()).expect("a workspace line");
    assert_eq!(line["state"], "overrides");
    assert!(
        line["next"]
            .as_str()
            .expect("next")
            .contains("--project --force")
    );

    let report = enable(true).expect("forced");
    let text = lines(&report);
    assert!(!report.failed, "{text}");
    assert!(
        text.contains("next: commit .vscode/settings.json and .dartq/ide/trampoline.dart"),
        "{text}"
    );
    assert_eq!(
        home.read("repo/.vscode/settings.json"),
        REPO_SETTINGS.replace("script/ide/proxy.dill", PROJECT_TRAMPOLINE)
    );
    let trampoline = home.read("repo/.dartq/ide/trampoline.dart");
    assert_eq!(trampoline, super::super::TRAMPOLINE);
    assert!(
        !trampoline.contains(&*home.path().to_string_lossy()),
        "no machine path in a committed file"
    );
    assert_eq!(home.read(".dartq/dartq.yaml"), "ide:\n  enabled: true\n");
    assert_eq!(
        workspace_line(&repo, &home.path()).expect("line")["state"],
        "configured"
    );

    // The user-level face leaves the repository alone.
    let off = home.disable(Os::Mac, true);
    assert!(lines(&off).contains("purge: kept"), "{}", lines(&off));
    assert_eq!(
        home.read("repo/.vscode/settings.json"),
        REPO_SETTINGS.replace("script/ide/proxy.dill", PROJECT_TRAMPOLINE)
    );

    let off = disable_project(&home.path(), &repo, true);
    assert!(!off.failed, "{}", lines(&off));
    assert_eq!(home.read("repo/.vscode/settings.json"), REPO_SETTINGS);
    assert!(
        !repo.join(".dartq").exists(),
        "the trampoline and its directories went"
    );
}

#[test]
fn a_project_without_settings_gets_them_and_loses_them_again() {
    let home = Home::new();
    home.dir("repo");
    let repo = home.path().join("repo");
    let report = enable_project(
        &home.path(),
        &repo,
        Path::new("tool/dartq.dart"),
        false,
        false,
        &yaml_ok,
    )
    .expect("enables");
    assert!(!report.failed, "{}", lines(&report));
    assert_eq!(
        home.read("repo/.vscode/settings.json"),
        "{\n  \"dart.analyzerPath\": \"tool/dartq.dart\"\n}\n"
    );
    assert!(repo.join("tool/dartq.dart").is_file());
    // A later edit of the settings: disable takes out only its key.
    let edited = home
        .read("repo/.vscode/settings.json")
        .replace("\n}", ",\n  \"a\": 1\n}");
    home.put("repo/.vscode/settings.json", &edited);
    disable_project(&home.path(), &repo, false);
    assert_eq!(
        home.read("repo/.vscode/settings.json"),
        "{\n  \"a\": 1\n}\n"
    );
    assert!(
        repo.join("tool/dartq.dart").is_file(),
        "kept without --purge"
    );

    for bad in ["../outside.dart", "/abs/t.dart", ""] {
        let error = enable_project(&home.path(), &repo, Path::new(bad), false, false, &yaml_ok)
            .expect_err("refused");
        assert!(error.contains("inside the repository"), "{bad}: {error}");
    }
}

#[test]
fn an_outdated_project_trampoline_says_so() {
    let home = Home::new();
    home.put(
        "repo/.vscode/settings.json",
        &format!("{{\"dart.analyzerPath\": \"{PROJECT_TRAMPOLINE}\"}}"),
    );
    let first = super::super::TRAMPOLINE
        .lines()
        .next()
        .expect("a first line");
    home.put(
        &format!("repo/{PROJECT_TRAMPOLINE}"),
        &format!("{first}\n// older\n"),
    );
    let line = workspace_line(&home.path().join("repo"), &home.path()).expect("line");
    assert_eq!(line["state"], "outdated");
    assert!(
        workspace_line(&home.path(), &home.path()).is_none(),
        "no workspace settings"
    );
}
