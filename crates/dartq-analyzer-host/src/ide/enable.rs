//! `dartq ide enable | disable | status`: the one-time wiring of the IDEs
//! to the proxy.
//!
//! * **Where things live.** `~/.dartq/ide/trampoline.dart` is the
//!   program both IDEs are pointed at (source, so any SDK runs it);
//!   `~/.dartq/ide/dartq` is a one-line text file naming the dartq it
//!   starts — the entry `PATH` resolves, never a versioned install path,
//!   so an upgrade keeps it valid (a text file rather than a symlink: the
//!   trampoline runs the named path exactly as a shell would). Neither
//!   Dart-Code nor the JetBrains plugin can be pointed anywhere else.
//! * **A repository** (`enable --project`): the same trampoline inside it
//!   and its `.vscode/settings.json` pointing there by a relative path,
//!   which Dart-Code resolves against the workspace folder and which wins
//!   over the user setting. The trampoline names no path, so the pair can
//!   be committed; its records stay under the user's `~/.dartq/ide`, and
//!   only `disable --project` touches them.
//! * **VS Code family.** One key, `"dart.analyzerPath"`, in the user's
//!   `settings.json`, edited at the text level (`enable/jsonc.rs`):
//!   comments and every other member stay byte for byte. The user data
//!   directory is VS Code's own rule (`userDataPath.ts`): `$VSCODE_APPDATA/
//!   <product>`, else `~/Library/Application Support/<product>` on macOS
//!   and `${XDG_CONFIG_HOME:-~/.config}/<product>` on Linux; portable
//!   installs and `--user-data-dir` cannot be seen from here. Only a
//!   product with the Dart extension installed is edited: without it the
//!   key would be an unknown setting, and Settings Sync only knows to keep
//!   the machine-scoped key off other machines when the extension that
//!   declares it is installed.
//! * **JetBrains family.** One line, `-Ddart.server.vm.options=<trampoline>`,
//!   in the user vmoptions file the launcher reads (intellij-community
//!   `XPlatLauncher/src/default.rs` `get_user_vm_options_file`): the file
//!   `$<PRODUCT>_VM_OPTIONS` names, else a `<install>.vmoptions` beside the
//!   installation (Toolbox style), else `<config>/<launcher vmoptions
//!   name>` — `idea.vmoptions` on macOS, `idea64.vmoptions` on Linux
//!   (`VMOptions.getFileName`). `<config>` is `~/Library/Application
//!   Support/<vendor>/<selector>` or `${XDG_CONFIG_HOME:-~/.config}/
//!   <vendor>/<selector>` (`PathManager.getDefaultConfigPathFor`), whatever
//!   `idea.config.path` says. The Registry resolves a key's user value
//!   first, then the JVM system property (`RegistryValue
//!   .resolveRequiredValue`): a value set in `options/ide.general.xml`
//!   wins, so that file is only read, and a conflict there is a skip. Only
//!   the Dart plugin reads `dart.server.vm.options`, so the line is inert
//!   in a product without it, and every product found is configured.
//! * **The switch.** `ide.enabled` in the global `~/.dartq/dartq.yaml`
//!   (`enable/yaml.rs`); `DARTQ_IDE` overrides it ([`super::mode`]).
//!
//! `enable` and `disable` hold `~/.dartq/ide/.lock`: a second run refuses
//! instead of interleaving. Per file, the original is copied to
//! `~/.dartq/ide/backup/<millis>-<name>.<ext>` and recorded in
//! `state.json` before the file is replaced by a rename of a synced
//! sibling, and only if it still holds the bytes the edit was planned on;
//! an interruption at any point leaves either the old file or the new one,
//! and a record `disable` can act on. `disable` puts a file back byte for
//! byte from its backup when it is still as `enable` left it, and
//! otherwise reverts only dartq's own edit. A file reached through a
//! symlink (a dotfiles repository, shared with machines that may lack
//! dartq) is only edited with `--force`. Nothing here looks outside the
//! [`Machine`] it is given.

mod jsonc;
mod yaml;

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use dartq_source::{Replaced, replace_if_unchanged};
use serde::{Deserialize, Serialize};

/// The VS Code setting that names the language server's script.
const ANALYZER_PATH: &str = "dart.analyzerPath";
/// The JetBrains Registry key, as the JVM system property that sets it.
const VM_OPTIONS: &str = "dart.server.vm.options";
/// The VS Code family: the product (user data directory) name and the
/// home directory holding its `extensions`.
const VSCODE: [(&str, &str); 6] = [
    ("Code", ".vscode"),
    ("Code - Insiders", ".vscode-insiders"),
    ("Cursor", ".cursor"),
    ("Windsurf", ".windsurf"),
    ("VSCodium", ".vscode-oss"),
    ("Kiro", ".kiro"),
];
/// The Dart extension's directory prefix under `extensions`.
const DART_CODE: &str = "dart-code.dart-code-";
/// JetBrains products by config-directory prefix (the directory is
/// `<prefix><version>`): the launcher's script name and the base of its
/// `<BASE>_VM_OPTIONS` variable. An installation's `product-info.json`
/// supersedes the table.
const PRODUCTS: [(&str, &str, &str); 18] = [
    ("IntelliJIdea", "idea", "IDEA"),
    ("IdeaIC", "idea", "IDEA"),
    ("AndroidStudio", "studio", "STUDIO"),
    ("AndroidStudioPreview", "studio", "STUDIO"),
    ("WebStorm", "webstorm", "WEBIDE"),
    ("PyCharm", "pycharm", "PYCHARM"),
    ("PyCharmCE", "pycharm", "PYCHARM"),
    ("GoLand", "goland", "GOLAND"),
    ("CLion", "clion", "CLION"),
    ("PhpStorm", "phpstorm", "PHPSTORM"),
    ("RubyMine", "rubymine", "RUBYMINE"),
    ("Rider", "rider", "RIDER"),
    ("DataGrip", "datagrip", "DATAGRIP"),
    ("DataSpell", "dataspell", "DATASPELL"),
    ("RustRover", "rustrover", "RUSTROVER"),
    ("Aqua", "aqua", "AQUA"),
    ("Writerside", "writerside", "WRITERSIDE"),
    ("AppCode", "appcode", "APPCODE"),
];
/// What `status` cannot see.
const UNDETECTED: [&str; 4] = [
    "Windows",
    "remote IDEs (SSH, WSL, Dev Containers)",
    "VS Code portable mode and --user-data-dir",
    "a <PRODUCT>_VM_OPTIONS file set only in the IDE's own environment",
];

/// The platforms whose IDE directories are known.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Mac,
    Linux,
}

impl Os {
    #[must_use]
    pub fn current() -> Option<Self> {
        if cfg!(target_os = "macos") {
            Some(Self::Mac)
        } else if cfg!(target_os = "linux") {
            Some(Self::Linux)
        } else {
            None
        }
    }
}

/// The machine the IDEs live on: the home, the environment variables the
/// IDEs' path rules read, and the directories installations sit in.
pub struct Machine {
    pub home: PathBuf,
    pub os: Os,
    /// `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `VSCODE_APPDATA` and every
    /// `*_VM_OPTIONS`, as set.
    pub env: BTreeMap<String, String>,
    /// Where JetBrains installations are looked for (`product-info.json`),
    /// and how many directory levels down.
    pub installs: Vec<(PathBuf, usize)>,
}

impl Machine {
    /// The machine as the IDEs' own rules see it from `home` and nothing
    /// else: no environment, installations only under `home`.
    #[must_use]
    pub fn new(home: &Path, os: Os) -> Self {
        let mut machine = Self {
            home: home.to_path_buf(),
            os,
            env: BTreeMap::new(),
            installs: Vec::new(),
        };
        machine.installs = machine.home_installs();
        machine
    }

    /// This machine: [`Self::new`] plus the process environment and the
    /// system-wide installation directories.
    #[must_use]
    pub fn current(home: &Path, os: Os) -> Self {
        let mut machine = Self::new(home, os);
        machine.env = std::env::vars()
            .filter(|(name, _)| {
                matches!(
                    name.as_str(),
                    "XDG_CONFIG_HOME" | "XDG_DATA_HOME" | "VSCODE_APPDATA"
                ) || name.ends_with("_VM_OPTIONS")
            })
            .collect();
        machine.installs = machine.home_installs();
        machine.installs.extend(match os {
            Os::Mac => vec![(PathBuf::from("/Applications"), 2)],
            Os::Linux => vec![(PathBuf::from("/opt"), 1), (PathBuf::from("/snap"), 2)],
        });
        machine
    }

    /// `~/Applications` (Toolbox 2.x on macOS) and Toolbox's own `apps`
    /// (Toolbox 2.x on Linux, 1.x's `<id>/ch-0/<build>` everywhere).
    fn home_installs(&self) -> Vec<(PathBuf, usize)> {
        let toolbox = (self.data().join("JetBrains/Toolbox/apps"), 3);
        match self.os {
            Os::Mac => vec![(self.home.join("Applications"), 2), toolbox],
            Os::Linux => vec![toolbox],
        }
    }

    /// An absolute path in `name`, as the XDG rules require.
    fn var(&self, name: &str) -> Option<PathBuf> {
        self.env
            .get(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    }

    /// Where the VS Code family and JetBrains keep configuration.
    fn config(&self) -> PathBuf {
        match self.os {
            Os::Mac => self.home.join("Library/Application Support"),
            Os::Linux => self
                .var("XDG_CONFIG_HOME")
                .unwrap_or_else(|| self.home.join(".config")),
        }
    }

    /// Where JetBrains keeps plugins (Linux) and Toolbox its apps.
    fn data(&self) -> PathBuf {
        match self.os {
            Os::Mac => self.home.join("Library/Application Support"),
            Os::Linux => self
                .var("XDG_DATA_HOME")
                .unwrap_or_else(|| self.home.join(".local/share")),
        }
    }
}

/// What a run printed and whether any step failed.
#[derive(Debug, Default)]
pub struct Report {
    pub lines: Vec<String>,
    pub failed: bool,
}

struct Paths {
    dir: PathBuf,
    trampoline: PathBuf,
    dartq: PathBuf,
    state: PathBuf,
    backups: PathBuf,
    config: PathBuf,
}

impl Paths {
    fn of(home: &Path) -> Self {
        let dartq_dir = home.join(".dartq");
        let dir = dartq_dir.join("ide");
        Self {
            trampoline: dir.join("trampoline.dart"),
            dartq: dir.join("dartq"),
            state: dir.join("state.json"),
            backups: dir.join("backup"),
            config: dartq_dir.join("dartq.yaml"),
            dir,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Vscode,
    Jetbrains,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Vscode => "vscode",
            Self::Jetbrains => "jetbrains",
        }
    }
}

/// One IDE configuration dartq could edit.
struct Target {
    name: String,
    kind: Kind,
    /// `settings.json`, or the vmoptions file; `None` when it cannot be
    /// named (then `skip` says why).
    file: Option<PathBuf>,
    /// The JetBrains config directory whose Registry values win.
    registry: Option<PathBuf>,
    /// Why a write is not made (an existing configuration still counts).
    skip: Option<String>,
    /// Whether the Dart plugin is installed (JetBrains).
    dart: Option<bool>,
    /// The repository a `--project` target belongs to.
    project: Option<PathBuf>,
}

/// What `enable` records per file it wrote.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    file: PathBuf,
    kind: Kind,
    /// The file as it was, when it existed.
    backup: Option<PathBuf>,
    /// The blake3 of what was written: equal to the file's now means
    /// nothing touched it since.
    written: String,
    /// The raw value `--force` replaced.
    previous: Option<String>,
    /// The repository of a `--project` edit; user-level `disable` leaves
    /// it alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<PathBuf>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    entries: Vec<Entry>,
}

impl State {
    fn load(paths: &Paths) -> Self {
        fs::read(&paths.state)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self, paths: &Paths) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(self).expect("state serializes");
        write_atomic(&paths.state, &bytes).map_err(|error| io_error(&paths.state, &error))
    }
}

fn io_error(path: &Path, error: &io::Error) -> String {
    match error.kind() {
        io::ErrorKind::PermissionDenied => format!(
            "{}: permission denied (check the file's owner; dartq ide never needs sudo)",
            path.display()
        ),
        _ => format!("{}: {error}", path.display()),
    }
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(blake3::hash(bytes).as_bytes())
}

/// The file's text; `None` when it does not exist.
fn read(path: &Path) -> Result<Option<String>, String> {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| format!("{} is not UTF-8", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(path, &error)),
    }
}

/// `path`'s content replaced by a rename of a synced sibling: a reader,
/// or a crash, sees the old file or the new one. A symlinked file is
/// written through, and the permissions stay.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let parent = real.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let name = real
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let tmp = parent.join(format!(".{name}.dartq-{}.tmp", std::process::id()));
    let written = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        if let Ok(meta) = fs::metadata(&real) {
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()?;
        fs::rename(&tmp, &real)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// [`write_atomic`] for a file someone else edits too (an editor's
/// settings, the user's config): the write lands only while the file still
/// holds `original` (`None`: absent), so an edit made since the read
/// survives and the run says so.
fn write_over(path: &Path, original: Option<&str>, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| io_error(parent, &error))?;
    }
    match replace_if_unchanged(path, original.map(str::as_bytes), bytes) {
        Ok(Replaced::Written) => Ok(()),
        Ok(Replaced::Changed) => Err(format!(
            "{}: the file changed while dartq was editing it; run this again",
            path.display()
        )),
        Err(error) => Err(io_error(path, &error)),
    }
}

/// `enable`'s and `disable`'s exclusion: held until dropped.
struct Lock(#[allow(dead_code)] fs::File);

/// How long a held lock is retried before the run refuses. A process
/// spawned by any thread holds a copy of every descriptor from its fork
/// to its exec — the lock's too, which keeps the lock taken after its
/// owner dropped it — so a lock found held may be free a moment later.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

fn lock(paths: &Paths) -> Result<Lock, String> {
    let path = paths.dir.join(".lock");
    fs::create_dir_all(&paths.dir).map_err(|error| io_error(&paths.dir, &error))?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|error| io_error(&path, &error))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd as _;
        let deadline = std::time::Instant::now() + LOCK_WAIT;
        // SAFETY: flock on an fd this function owns; no memory is passed.
        while unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            if std::time::Instant::now() >= deadline {
                return Err(
                    "another `dartq ide enable` or `disable` is running; run this again once it \
                     ends"
                        .into(),
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    Ok(Lock(file))
}

/// The directory entries of `dir`, sorted; none when it cannot be read.
fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    paths.sort();
    paths
}

/// The VS Code family products with a user data directory.
fn detect_vscode(machine: &Machine, targets: &mut Vec<Target>) {
    let root = machine
        .var("VSCODE_APPDATA")
        .unwrap_or_else(|| machine.config());
    for (name, folder) in VSCODE {
        let user = root.join(name).join("User");
        if !user.is_dir() {
            continue;
        }
        let extensions = machine.home.join(folder).join("extensions");
        let dart = entries(&extensions).iter().any(|path| {
            path.is_dir()
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.to_ascii_lowercase().starts_with(DART_CODE))
        });
        targets.push(Target {
            name: name.to_owned(),
            kind: Kind::Vscode,
            file: Some(user.join("settings.json")),
            registry: None,
            skip: (!dart).then(|| {
                format!(
                    "the Dart extension is not installed in ~/{folder}/extensions; \
                     install it, then run `dartq ide enable` again"
                )
            }),
            dart: Some(dart),
            project: None,
        });
    }
}

/// One JetBrains installation, from its `product-info.json`.
struct Install {
    vendor: String,
    selector: String,
    /// The launcher's vmoptions file name (`idea.vmoptions`).
    vmoptions: String,
    env: String,
    /// The Toolbox-style `<install>.vmoptions` beside it.
    beside: PathBuf,
}

/// The installation at `path` described by its `product-info.json`.
fn install(path: &Path, os: Os) -> Option<Install> {
    let info = match os {
        Os::Mac => path.join("Contents/Resources/product-info.json"),
        Os::Linux => path.join("product-info.json"),
    };
    let info: serde_json::Value = serde_json::from_slice(&fs::read(info).ok()?).ok()?;
    let os = match os {
        Os::Mac => "macOS",
        Os::Linux => "Linux",
    };
    let launch = info["launch"].as_array()?;
    let launch = launch
        .iter()
        .find(|entry| entry["os"] == os)
        .or_else(|| launch.first())?;
    let text = |value: &serde_json::Value| value.as_str().map(str::to_owned);
    let mut beside = path.as_os_str().to_owned();
    beside.push(".vmoptions");
    Some(Install {
        vendor: text(&info["productVendor"])?,
        selector: text(&info["dataDirectoryName"])?,
        vmoptions: launch["vmOptionsFilePath"]
            .as_str()?
            .rsplit('/')
            .next()?
            .to_owned(),
        env: text(&info["envVarBaseName"]).unwrap_or_default(),
        beside: beside.into(),
    })
}

/// The installations under `dir`, `depth` levels down at most: a macOS
/// `.app` with `Contents/Resources/product-info.json`, a Linux directory
/// with `product-info.json` (Toolbox 1.x nests them in `<id>/ch-0/<build>`).
fn find_installs(dir: &Path, os: Os, depth: usize, found: &mut Vec<Install>) {
    for path in entries(dir) {
        let app = path.extension().is_some_and(|ext| ext == "app");
        if !path.is_dir() {
            continue;
        }
        if let Some(install) = (os == Os::Linux || app)
            .then(|| install(&path, os))
            .flatten()
        {
            found.push(install);
        } else if depth > 0 && !app {
            find_installs(&path, os, depth - 1, found);
        }
    }
}

/// `<config>/idea.properties`' keys, `${user.home}` and `~` expanded.
fn idea_properties(config: &Path, home: &Path) -> BTreeMap<String, PathBuf> {
    let text = fs::read_to_string(config.join("idea.properties")).unwrap_or_default();
    text.lines()
        .filter_map(|line| line.trim().split_once('='))
        .filter(|(key, _)| !key.starts_with('#') && !key.starts_with('!'))
        .map(|(key, value)| {
            let home = home.to_string_lossy();
            let mut value = value.trim().replace("${user.home}", &home);
            if let Some(rest) = value.strip_prefix('~') {
                value = format!("{home}{rest}");
            }
            (key.trim().to_owned(), PathBuf::from(value))
        })
        .collect()
}

/// Whether the product at `config` has the Dart plugin, by
/// `PathManager.getPluginsDir` (`idea.plugins.path`, else
/// `<idea.config.path>/plugins`, else `<config>/plugins` on macOS and
/// `${XDG_DATA_HOME:-~/.local/share}/<vendor>/<selector>` on Linux) or the
/// IDE's own list of bundled plugins.
fn has_dart(machine: &Machine, vendor: &str, selector: &str, config: &Path) -> bool {
    let properties = idea_properties(config, &machine.home);
    let plugins = properties
        .get("idea.plugins.path")
        .cloned()
        .or_else(|| {
            properties
                .get("idea.config.path")
                .map(|c| c.join("plugins"))
        })
        .unwrap_or_else(|| match machine.os {
            Os::Mac => config.join("plugins"),
            Os::Linux => machine.data().join(vendor).join(selector),
        });
    let bundled = fs::read_to_string(config.join("bundled_plugins.txt")).is_ok_and(|text| {
        text.lines()
            .any(|line| line.split('|').next() == Some("Dart"))
    });
    plugins.join("Dart").is_dir() || config.join("plugins/Dart").is_dir() || bundled
}

/// The JetBrains products: every installation found and every versioned
/// config directory of a known product.
fn detect_jetbrains(machine: &Machine, targets: &mut Vec<Target>) {
    /// One product's vmoptions file, before the plugin and conflict checks.
    struct Product {
        vendor: String,
        selector: String,
        file: Option<PathBuf>,
        /// The `<BASE>` of `<BASE>_VM_OPTIONS`.
        env: Option<String>,
        /// Set when the file is the one beside an installation.
        beside: bool,
    }

    let bits = if machine.os == Os::Linux { "64" } else { "" };
    let mut products = Vec::new();
    for vendor in ["JetBrains", "Google"] {
        for config in entries(&machine.config().join(vendor)) {
            let Some(selector) = config.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let prefix = selector.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
            if prefix.len() == selector.len() || !config.is_dir() {
                continue;
            }
            let known = PRODUCTS.iter().find(|(known, ..)| *known == prefix);
            products.push(Product {
                vendor: vendor.to_owned(),
                selector: selector.to_owned(),
                file: known.map(|(_, script, _)| config.join(format!("{script}{bits}.vmoptions"))),
                env: known.map(|(.., env)| (*env).to_owned()),
                beside: false,
            });
        }
    }
    let mut installs = Vec::new();
    for (dir, depth) in &machine.installs {
        find_installs(dir, machine.os, depth.saturating_sub(1), &mut installs);
    }
    for install in installs {
        let env = Some(install.env).filter(|env| !env.is_empty());
        let beside = install.beside.is_file();
        let same = products.iter().position(|product| {
            product.vendor == install.vendor && product.selector == install.selector
        });
        let file = if beside {
            install.beside
        } else {
            let config = machine
                .config()
                .join(&install.vendor)
                .join(&install.selector);
            if !config.is_dir() {
                // Never started: nothing to configure yet, and no
                // directory of the IDE's is created for it.
                continue;
            }
            config.join(&install.vmoptions)
        };
        match same {
            Some(at) if !beside => {
                let product = &mut products[at];
                product.file = Some(file);
                product.env = env.or(product.env.take());
            }
            _ => products.push(Product {
                vendor: install.vendor,
                selector: install.selector,
                file: Some(file),
                env,
                beside,
            }),
        }
    }
    for product in products {
        let config = machine
            .config()
            .join(&product.vendor)
            .join(&product.selector);
        let dart = has_dart(machine, &product.vendor, &product.selector, &config);
        if product.file.is_none() && !dart {
            // Not a known product, and no Dart plugin to wire.
            continue;
        }
        if product.file.is_some() && targets.iter().any(|target| target.file == product.file) {
            continue;
        }
        let skip = if product.file.is_none() {
            Some("an unknown JetBrains product: its vmoptions file name is not known".to_owned())
        } else {
            product
                .env
                .map(|env| format!("{env}_VM_OPTIONS"))
                .filter(|name| machine.env.contains_key(name))
                .map(|name| {
                    format!(
                        "{name} is set, so the launcher reads only the file it names; \
                         add -D{VM_OPTIONS}=<trampoline> there by hand"
                    )
                })
        };
        let registry = idea_properties(&config, &machine.home)
            .remove("idea.config.path")
            .unwrap_or(config);
        let name = match (&product.file, product.beside) {
            (Some(file), true) => format!("{} ({})", product.selector, file.display()),
            _ => product.selector,
        };
        targets.push(Target {
            name,
            kind: Kind::Jetbrains,
            file: product.file,
            registry: Some(registry),
            skip,
            dart: Some(dart),
            project: None,
        });
    }
}

/// The IDE configurations on this machine.
fn detect(machine: &Machine) -> Vec<Target> {
    let mut targets = Vec::new();
    detect_vscode(machine, &mut targets);
    detect_jetbrains(machine, &mut targets);
    targets
}

/// What `enable` would do to one target.
enum Plan {
    Configured,
    Skip(String),
    Write {
        text: String,
        previous: Option<String>,
        /// The file's text the edit was planned on.
        original: Option<String>,
    },
}

fn is_ours(raw: &str, trampoline: &str) -> bool {
    serde_json::from_str::<String>(raw).is_ok_and(|value| value == trampoline)
}

fn vm_line(trampoline: &str) -> String {
    format!("-D{VM_OPTIONS}={trampoline}")
}

fn plan(target: &Target, trampoline: &str, force: bool) -> Plan {
    let Some(file) = &target.file else {
        return Plan::Skip(target.skip.clone().unwrap_or_default());
    };
    let planned = match target.kind {
        Kind::Vscode => plan_vscode(file, trampoline, force),
        Kind::Jetbrains => plan_jetbrains(target, file, trampoline),
    };
    match planned {
        Plan::Write { .. } if target.skip.is_some() => {
            Plan::Skip(target.skip.clone().expect("checked"))
        }
        Plan::Write { .. } if linked(file) && !force => Plan::Skip(format!(
            "{} is a symlink, likely shared with other machines, where the IDE would \
             not start its analysis server without dartq; use --force to edit it anyway",
            file.display()
        )),
        planned => planned,
    }
}

/// Whether `file` or its directory is a symlink.
fn linked(file: &Path) -> bool {
    file.is_symlink() || file.parent().is_some_and(Path::is_symlink)
}

fn plan_vscode(file: &Path, trampoline: &str, force: bool) -> Plan {
    let original = match read(file) {
        Ok(text) => text,
        Err(error) => return Plan::Skip(error),
    };
    let body = original.as_deref().unwrap_or_default();
    let literal = serde_json::to_string(trampoline).expect("a string serializes");
    if body.trim().is_empty() {
        return Plan::Write {
            text: format!("{{\n  \"{ANALYZER_PATH}\": {literal}\n}}\n"),
            previous: None,
            original,
        };
    }
    let cannot = |error: String| {
        Plan::Skip(format!(
            "cannot edit settings.json safely ({error}); fix the file in the editor \
             or add \"{ANALYZER_PATH}\": {literal} by hand"
        ))
    };
    let current = match jsonc::get(body, ANALYZER_PATH) {
        Ok(current) => current,
        Err(error) => return cannot(error),
    };
    if current.is_some_and(|raw| is_ours(raw, trampoline)) {
        return Plan::Configured;
    }
    if let Some(raw) = current
        && !force
    {
        return Plan::Skip(format!(
            "{ANALYZER_PATH} is already set to {raw}; use --force to replace it \
             (disable puts it back)"
        ));
    }
    match jsonc::set(body, ANALYZER_PATH, &literal) {
        Ok(text) => Plan::Write {
            text,
            previous: current.map(str::to_owned),
            original,
        },
        Err(error) => cannot(error),
    }
}

fn plan_jetbrains(target: &Target, file: &Path, trampoline: &str) -> Plan {
    if let Some(config) = &target.registry {
        let general = config.join("options").join("ide.general.xml");
        match read(&general) {
            Ok(Some(xml)) if xml.contains(VM_OPTIONS) => {
                return Plan::Skip(format!(
                    "the Registry sets {VM_OPTIONS} ({}), which takes precedence; clear it \
                     in Help > Find Action > Registry, then run `dartq ide enable` again",
                    general.display()
                ));
            }
            Err(error) => return Plan::Skip(error),
            _ => {}
        }
    }
    let original = match read(file) {
        Ok(text) => text,
        Err(error) => return Plan::Skip(error),
    };
    let mut body = original.clone().unwrap_or_default();
    let line = vm_line(trampoline);
    let prefix = format!("-D{VM_OPTIONS}=");
    for existing in body.lines().map(str::trim) {
        if existing == line {
            return Plan::Configured;
        }
        if existing.starts_with(&prefix) {
            return Plan::Skip(format!(
                "{} already sets {existing}; remove that line to let dartq set it",
                file.display()
            ));
        }
    }
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&line);
    body.push('\n');
    Plan::Write {
        text: body,
        previous: None,
        original,
    }
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis())
}

/// Copies `bytes` to a fresh file under the backup directory. A backup
/// is a whole settings file (tokens included, for some users), so the
/// directory is the user's alone (0700) and each copy 0600.
fn back_up(paths: &Paths, target: &Target, bytes: &[u8]) -> Result<PathBuf, String> {
    super::private_dir(&paths.backups).map_err(|error| io_error(&paths.backups, &error))?;
    let name: String = target
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let ext = match target.kind {
        Kind::Vscode => "json",
        Kind::Jetbrains => "vmoptions",
    };
    let millis = now_millis();
    for suffix in 0.. {
        let tag = if suffix == 0 {
            String::new()
        } else {
            format!("-{suffix}")
        };
        let path = paths.backups.join(format!("{millis}-{name}{tag}.{ext}"));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(&path) {
            Ok(mut file) => {
                file.write_all(bytes)
                    .and_then(|()| file.sync_all())
                    .map_err(|error| io_error(&path, &error))?;
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(&path, &error)),
        }
    }
    unreachable!("the suffix range is unbounded")
}

/// Writes one planned change: the backup and its record first, then the
/// file — only if it still holds `original`.
fn apply(
    paths: &Paths,
    target: &Target,
    file: &Path,
    text: &str,
    previous: Option<String>,
    original: Option<&str>,
    state: &mut State,
) -> Result<(), String> {
    if read(file)?.as_deref() != original {
        return Err("the file changed while dartq was editing it; run this again".into());
    }
    let backup = original
        .map(|original| back_up(paths, target, original.as_bytes()))
        .transpose()?;
    state.entries.retain(|entry| entry.file != file);
    state.entries.push(Entry {
        file: file.to_path_buf(),
        kind: target.kind,
        backup,
        written: digest(text.as_bytes()),
        previous,
        project: target.project.clone(),
    });
    state.save(paths)?;
    write_over(file, original, text.as_bytes()).inspect_err(|_| {
        state.entries.retain(|entry| entry.file != file);
        let _ = state.save(paths);
    })
}

/// Writes `bytes` to `path` unless it already holds them; the verdict.
fn put(path: &Path, bytes: &[u8], dry_run: bool) -> Result<&'static str, String> {
    if fs::read(path).is_ok_and(|current| current == bytes) {
        return Ok("up to date");
    }
    if !dry_run {
        write_atomic(path, bytes).map_err(|error| io_error(path, &error))?;
    }
    Ok(if dry_run { "would write" } else { "written" })
}

/// Why `home` cannot hold the trampoline: JetBrains splits
/// `dart.server.vm.options` on spaces.
fn check_trampoline(path: &Path) -> Result<&str, String> {
    let text = path
        .to_str()
        .ok_or_else(|| format!("{} is not UTF-8", path.display()))?;
    if text.chars().any(char::is_whitespace) {
        return Err(format!(
            "{text} contains whitespace, and JetBrains splits {VM_OPTIONS} on spaces; \
             enable needs a home directory without whitespace"
        ));
    }
    Ok(text)
}

/// Why `dartq` cannot be the program the trampoline runs.
fn check_dartq(dartq: &Path) -> Result<&str, String> {
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(dartq)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    #[cfg(not(unix))]
    let executable = dartq.is_file();
    if !dartq.is_absolute() || !executable {
        return Err(format!(
            "{} is not an absolute path to an executable dartq",
            dartq.display()
        ));
    }
    dartq
        .to_str()
        .filter(|text| !text.contains('\n'))
        .ok_or_else(|| format!("{} is not a usable path", dartq.display()))
}

/// One step's line: its state, or the failure that marks the run failed.
fn step(report: &mut Report, subject: &str, result: Result<String, String>) {
    match result {
        Ok(state) => report.lines.push(format!("{subject}: {state}")),
        Err(error) => {
            report.failed = true;
            report.lines.push(format!("{subject}: failed: {error}"));
        }
    }
}

/// `dartq ide enable`. `Err` is a refusal that wrote nothing; step
/// failures are in the [`Report`]. `validate` is the config schema's
/// check of a `dartq.yaml` text.
///
/// # Errors
///
/// The home directory cannot hold the trampoline, `dartq` is not an
/// executable file, another `enable`/`disable` runs, or the global
/// `dartq.yaml` is invalid or has an `ide` entry that cannot be edited
/// safely.
pub fn enable(
    machine: &Machine,
    dartq: &Path,
    force: bool,
    dry_run: bool,
    validate: &dyn Fn(&str) -> Result<(), String>,
) -> Result<Report, String> {
    let paths = Paths::of(&machine.home);
    let trampoline = check_trampoline(&paths.trampoline)?;
    let dartq_text = check_dartq(dartq)?;
    let switch = Switch::plan(&paths, validate)?;
    let _lock = if dry_run { None } else { Some(lock(&paths)?) };

    let mut report = Report::default();
    if dry_run {
        report.lines.push("dry run: nothing is written".into());
    }
    step(
        &mut report,
        "trampoline",
        put(&paths.trampoline, super::TRAMPOLINE.as_bytes(), dry_run)
            .map(|verdict| format!("{verdict} {trampoline}")),
    );
    step(
        &mut report,
        "dartq",
        put(&paths.dartq, format!("{dartq_text}\n").as_bytes(), dry_run)
            .map(|verdict| format!("{verdict} {dartq_text}")),
    );
    let targets = detect(machine);
    if targets.is_empty() {
        report.lines.push(
            "no VS Code-family or JetBrains IDE found; run `dartq ide enable` again after \
             installing one"
                .into(),
        );
    }
    let mut state = State::load(&paths);
    let mut restart = Vec::new();
    for target in &targets {
        let verdict = match plan(target, trampoline, force) {
            Plan::Configured => Ok("already configured".to_owned()),
            Plan::Skip(reason) => Ok(format!("skipped: {reason}")),
            Plan::Write { .. } if dry_run => Ok("would configure".to_owned()),
            Plan::Write {
                text,
                previous,
                original,
            } => {
                let file = target.file.as_deref().expect("a write names its file");
                apply(
                    &paths,
                    target,
                    file,
                    &text,
                    previous,
                    original.as_deref(),
                    &mut state,
                )
                .map(|()| configured(target, &mut restart))
            }
        };
        step(&mut report, &target.name, verdict);
    }
    switch.apply(&paths, dry_run, &mut report);
    if !restart.is_empty() {
        report.lines.push(format!(
            "next: restart {} once (JetBrains reads vmoptions only at startup)",
            restart.join(", ")
        ));
    } else if !dry_run && !report.failed {
        report
            .lines
            .push("next: nothing; `dartq ide status` shows the live IDE sessions".into());
    }
    Ok(report)
}

/// `ide.enabled: true` in the global `dartq.yaml`, planned before anything
/// is written.
struct Switch {
    on: bool,
    /// The config as `plan` read it; `None` when absent.
    original: Option<String>,
    text: String,
}

impl Switch {
    fn plan(paths: &Paths, validate: &dyn Fn(&str) -> Result<(), String>) -> Result<Self, String> {
        let at = |error: String| format!("{}: {error}", paths.config.display());
        let original = read(&paths.config)?;
        let config = original.clone().unwrap_or_default();
        validate(&config).map_err(at)?;
        let text = yaml::set(&config, true).map_err(at)?;
        validate(&text).map_err(at)?;
        Ok(Self {
            on: yaml::get(&config) == Some(true),
            original,
            text,
        })
    }

    fn apply(&self, paths: &Paths, dry_run: bool, report: &mut Report) {
        let verdict = if self.on {
            Ok("ide.enabled is already true".to_owned())
        } else if dry_run {
            Ok("would set ide.enabled: true".to_owned())
        } else {
            write_over(
                &paths.config,
                self.original.as_deref(),
                self.text.as_bytes(),
            )
            .map(|()| "set ide.enabled: true".to_owned())
        };
        step(report, "config", verdict);
    }
}

/// The verdict of a target `enable` just wrote; JetBrains products join
/// the restart list.
fn configured(target: &Target, restart: &mut Vec<String>) -> String {
    match target.kind {
        Kind::Vscode => {
            "configured (the Dart extension restarts its analysis server by itself)".to_owned()
        }
        Kind::Jetbrains => {
            let selector = target.name.split(' ').next().unwrap_or_default();
            restart.push(selector.to_owned());
            if target.dart == Some(false) {
                format!(
                    "configured; restart {selector} once (no Dart plugin found: the line is \
                     inert until one is installed)"
                )
            } else {
                format!("configured; restart {selector} once")
            }
        }
    }
}

/// Puts one file back as it was before `enable`.
fn revert(
    kind: Kind,
    file: &Path,
    entry: Option<&Entry>,
    trampoline: &str,
) -> Result<&'static str, String> {
    let Some(current) = read(file)? else {
        return Ok("not configured");
    };
    if let Some(entry) = entry
        && digest(current.as_bytes()) == entry.written
    {
        match &entry.backup {
            None => fs::remove_file(file).map_err(|error| io_error(file, &error))?,
            Some(backup) => {
                let original = fs::read(backup).map_err(|error| io_error(backup, &error))?;
                write_over(file, Some(&current), &original)?;
            }
        }
        return Ok(if entry.backup.is_none() {
            "removed"
        } else {
            "restored"
        });
    }
    let reverted = match kind {
        Kind::Vscode => revert_vscode(&current, entry, trampoline)?,
        Kind::Jetbrains => {
            let line = vm_line(trampoline);
            let kept: String = current
                .split_inclusive('\n')
                .filter(|existing| existing.trim() != line)
                .collect();
            (kept != current).then_some(kept)
        }
    };
    match reverted {
        None => Ok("not configured"),
        Some(text) => {
            write_over(file, Some(&current), text.as_bytes())?;
            Ok("restored")
        }
    }
}

fn revert_vscode(
    current: &str,
    entry: Option<&Entry>,
    trampoline: &str,
) -> Result<Option<String>, String> {
    let cannot = |error: String| {
        format!("cannot edit settings.json safely ({error}); remove \"{ANALYZER_PATH}\" by hand")
    };
    let raw = jsonc::get(current, ANALYZER_PATH).map_err(cannot)?;
    if !raw.is_some_and(|raw| is_ours(raw, trampoline)) {
        return Ok(None);
    }
    let edited = match entry.and_then(|entry| entry.previous.as_deref()) {
        Some(previous) => jsonc::set(current, ANALYZER_PATH, previous),
        None => jsonc::remove(current, ANALYZER_PATH).map(|text| text.expect("the key was found")),
    };
    edited.map(Some).map_err(cannot)
}

/// `dartq ide disable`: every file `enable` edited goes back, and
/// `ide.enabled` is false. `purge` also deletes `~/.dartq/ide`.
pub fn disable(machine: &Machine, purge: bool) -> Report {
    let paths = Paths::of(&machine.home);
    let trampoline = paths.trampoline.to_string_lossy().into_owned();
    let mut report = Report::default();
    let guard = if paths.dir.is_dir() {
        match lock(&paths) {
            Ok(lock) => Some(lock),
            Err(error) => {
                report.failed = true;
                report.lines.push(format!("refused: {error}"));
                return report;
            }
        }
    } else {
        None
    };
    let mut state = State::load(&paths);
    let mut files: Vec<(String, Kind, PathBuf)> = detect(machine)
        .into_iter()
        .filter_map(|target| Some((target.name, target.kind, target.file?)))
        .collect();
    for entry in state.entries.iter().filter(|entry| entry.project.is_none()) {
        if !files.iter().any(|(_, _, file)| *file == entry.file) {
            files.push((
                entry.file.display().to_string(),
                entry.kind,
                entry.file.clone(),
            ));
        }
    }
    let mut restart = Vec::new();
    for (name, kind, file) in files {
        let entry = state.entries.iter().find(|entry| entry.file == file);
        match revert(kind, &file, entry, &trampoline) {
            Ok(verdict) => {
                if kind == Kind::Jetbrains && verdict != "not configured" {
                    restart.push(name.split(' ').next().unwrap_or_default().to_owned());
                }
                report.lines.push(format!("{name}: {verdict}"));
                state.entries.retain(|entry| entry.file != file);
            }
            Err(error) => {
                report.failed = true;
                report.lines.push(format!("{name}: failed: {error}"));
            }
        }
    }
    let config = match read(&paths.config) {
        Ok(config) => config.unwrap_or_default(),
        Err(error) => {
            report.failed = true;
            report.lines.push(format!("config: failed: {error}"));
            return report;
        }
    };
    if yaml::get(&config) == Some(true) {
        let off = yaml::set(&config, false)
            .and_then(|text| write_over(&paths.config, Some(&config), text.as_bytes()));
        match off {
            Ok(()) => report.lines.push("config: set ide.enabled: false".into()),
            Err(error) => {
                report.failed = true;
                report.lines.push(format!("config: failed: {error}"));
            }
        }
    } else {
        report
            .lines
            .push("config: ide.enabled is already off".into());
    }
    let projects: Vec<String> = state
        .entries
        .iter()
        .filter_map(|entry| entry.project.as_ref())
        .map(|root| root.display().to_string())
        .collect();
    if report.failed {
        let _ = state.save(&paths);
    } else if purge && (!restart.is_empty() || !projects.is_empty()) {
        // A running JetBrains IDE starts the trampoline it read at launch
        // until it restarts, and a project's backups live here: the
        // directory stays.
        let _ = keep(&state, &paths);
        let why = if restart.is_empty() {
            format!(
                "`dartq ide disable --project` still needs it for {}",
                projects.join(", ")
            )
        } else {
            format!(
                "{} still start the trampoline until restarted",
                restart.join(", ")
            )
        };
        report.lines.push(format!(
            "purge: kept {}: {why}; run `dartq ide disable --purge` again after that",
            paths.dir.display()
        ));
    } else if purge {
        drop(guard);
        match fs::remove_dir_all(&paths.dir) {
            Ok(()) => report.lines.push(format!("purged {}", paths.dir.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                report.failed = true;
                report
                    .lines
                    .push(format!("purge: failed: {}", io_error(&paths.dir, &error)));
            }
        }
    } else if let Err(error) = keep(&state, &paths) {
        report.failed = true;
        report.lines.push(format!("state: failed: {error}"));
    }
    if !restart.is_empty() {
        report.lines.push(format!(
            "next: restart {} once to stop using dartq",
            restart.join(", ")
        ));
    }
    report
}

/// Where `enable --project` puts a repository's trampoline by default,
/// relative to the repository.
pub const PROJECT_TRAMPOLINE: &str = ".dartq/ide/trampoline.dart";

/// Whether `text` is a trampoline dartq wrote, of this version or another.
fn is_trampoline(text: &str) -> bool {
    text.lines().next() == super::TRAMPOLINE.lines().next()
}

/// The `dart.analyzerPath` of a repository's trampoline: relative, which
/// Dart-Code resolves against the workspace folder (`resolvePaths`).
fn project_value(relative: &Path) -> Result<&str, String> {
    let inside = relative
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)));
    relative
        .to_str()
        .filter(|text| inside && !text.is_empty())
        .ok_or_else(|| {
            format!(
                "{} is not a relative path inside the repository",
                relative.display()
            )
        })
}

fn project_target(root: &Path) -> Target {
    Target {
        name: ".vscode/settings.json".into(),
        kind: Kind::Vscode,
        file: Some(root.join(".vscode").join("settings.json")),
        registry: None,
        skip: None,
        dart: None,
        project: Some(root.to_path_buf()),
    }
}

fn canonical(root: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(root).map_err(|error| io_error(root, &error))
}

/// `dartq ide enable --project`: the repository's own trampoline at
/// `relative`, and its `.vscode/settings.json` pointing at it — a
/// workspace setting wins over the user's, and once both files are
/// committed every clone uses dartq where it is installed and the stock
/// server where it is not. Also turns `ide.enabled` on for this user.
///
/// # Errors
///
/// `relative` leaves the repository, another `enable`/`disable` runs, or
/// the global `dartq.yaml` cannot take the switch.
pub fn enable_project(
    home: &Path,
    root: &Path,
    relative: &Path,
    force: bool,
    dry_run: bool,
    validate: &dyn Fn(&str) -> Result<(), String>,
) -> Result<Report, String> {
    let paths = Paths::of(home);
    let value = project_value(relative)?;
    let root = canonical(root)?;
    let switch = Switch::plan(&paths, validate)?;
    let _lock = if dry_run { None } else { Some(lock(&paths)?) };
    let mut report = Report::default();
    if dry_run {
        report.lines.push("dry run: nothing is written".into());
    }
    let target = project_target(&root);
    let file = target
        .file
        .as_deref()
        .expect("a project names its settings");
    let planned = plan(&target, value, force);
    if let Plan::Skip(reason) = &planned {
        // Without the setting, a trampoline in the repository is litter.
        report
            .lines
            .push(format!("{}: skipped: {reason}", target.name));
        report.lines.push(
            "note: JetBrains IDEs have no project-level entry; `dartq ide enable` wires them \
             per user"
                .into(),
        );
        return Ok(report);
    }
    let written = put(&root.join(relative), super::TRAMPOLINE.as_bytes(), dry_run);
    let mut changed = written.as_ref().is_ok_and(|verdict| *verdict == "written");
    step(
        &mut report,
        "trampoline",
        written.map(|verdict| format!("{verdict} {value}")),
    );
    let mut state = State::load(&paths);
    let verdict = match planned {
        Plan::Configured => Ok("already configured".to_owned()),
        Plan::Skip(_) => unreachable!("returned above"),
        Plan::Write { .. } if dry_run => Ok("would configure".to_owned()),
        Plan::Write {
            text,
            previous,
            original,
        } => apply(
            &paths,
            &target,
            file,
            &text,
            previous,
            original.as_deref(),
            &mut state,
        )
        .map(|()| {
            changed = true;
            format!("configured (\"{ANALYZER_PATH}\": \"{value}\")")
        }),
    };
    step(&mut report, &target.name, verdict);
    switch.apply(&paths, dry_run, &mut report);
    if changed {
        report.lines.push(format!(
            "next: commit .vscode/settings.json and {value}; VS Code picks the change up by \
             itself, and a clone without dartq gets the stock server"
        ));
    }
    report.lines.push(
        "note: JetBrains IDEs have no project-level entry; `dartq ide enable` wires them per user"
            .into(),
    );
    Ok(report)
}

/// The repository trampoline `settings` points at, relative to `root`.
fn project_trampoline(root: &Path, settings: &str) -> Option<String> {
    let raw = jsonc::get(settings, ANALYZER_PATH).ok()??;
    let value: String = serde_json::from_str(raw).ok()?;
    let path = root.join(project_value(Path::new(&value)).ok()?);
    fs::read_to_string(path)
        .is_ok_and(|text| is_trampoline(&text))
        .then_some(value)
}

/// `dartq ide disable --project`: the repository's `.vscode/settings.json`
/// back as it was; `purge` also deletes the trampoline it pointed at.
pub fn disable_project(home: &Path, root: &Path, purge: bool) -> Report {
    let paths = Paths::of(home);
    let mut report = Report::default();
    let root = match canonical(root) {
        Ok(root) => root,
        Err(error) => {
            report.failed = true;
            report.lines.push(format!("refused: {error}"));
            return report;
        }
    };
    let _lock = if paths.dir.is_dir() {
        match lock(&paths) {
            Ok(lock) => Some(lock),
            Err(error) => {
                report.failed = true;
                report.lines.push(format!("refused: {error}"));
                return report;
            }
        }
    } else {
        None
    };
    let target = project_target(&root);
    let file = target.file.clone().expect("a project names its settings");
    let mut state = State::load(&paths);
    let current = read(&file).ok().flatten().unwrap_or_default();
    let value =
        project_trampoline(&root, &current).unwrap_or_else(|| PROJECT_TRAMPOLINE.to_owned());
    let entry = state
        .entries
        .iter()
        .find(|entry| entry.file == file && entry.project.as_deref() == Some(&root));
    match revert(Kind::Vscode, &file, entry, &value) {
        Ok(verdict) => {
            report.lines.push(format!("{}: {verdict}", target.name));
            state.entries.retain(|entry| entry.file != file);
            if let Err(error) = keep(&state, &paths) {
                report.failed = true;
                report.lines.push(format!("state: failed: {error}"));
            }
        }
        Err(error) => {
            report.failed = true;
            report
                .lines
                .push(format!("{}: failed: {error}", target.name));
        }
    }
    let trampoline = root.join(&value);
    if purge
        && !report.failed
        && fs::read_to_string(&trampoline).is_ok_and(|text| is_trampoline(&text))
    {
        match fs::remove_file(&trampoline) {
            Ok(()) => {
                report.lines.push(format!("trampoline: removed {value}"));
                // Its directories go too when nothing else is in them.
                for dir in trampoline.ancestors().skip(1) {
                    if dir == root || fs::remove_dir(dir).is_err() {
                        break;
                    }
                }
            }
            Err(error) => {
                report.failed = true;
                report.lines.push(format!(
                    "trampoline: failed: {}",
                    io_error(&trampoline, &error)
                ));
            }
        }
    }
    report
        .lines
        .push("next: commit the change; `dartq ide disable` undoes the user-level wiring".into());
    report
}

/// The workspace `.vscode/settings.json` of `root` when it sets
/// `dart.analyzerPath`: that value wins over the user's, so the line says
/// whether it is dartq's trampoline and what to do when it is not.
fn workspace_line(root: &Path, home: &Path) -> Option<serde_json::Value> {
    let file = root.join(".vscode").join("settings.json");
    let text = read(&file).ok()??;
    let mut line = serde_json::json!({
        "ide": "workspace",
        "kind": "vscode",
        "file": file,
    });
    let raw = match jsonc::get(&text, ANALYZER_PATH) {
        Ok(Some(raw)) => raw,
        Ok(None) => return None,
        Err(error) => {
            line["state"] = "unreadable".into();
            line["reason"] = error.into();
            return Some(line);
        }
    };
    let value: Option<String> = serde_json::from_str(raw).ok();
    let target = value
        .as_deref()
        .map(|value| match value.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => root.join(value),
        });
    let content = target.and_then(|target| fs::read_to_string(target).ok());
    match content.as_deref() {
        Some(text) if text == super::TRAMPOLINE => line["state"] = "configured".into(),
        Some(text) if is_trampoline(text) => {
            line["state"] = "outdated".into();
            line["next"] = "run `dartq ide enable --project` to refresh the trampoline".into();
        }
        _ => {
            line["state"] = "overrides".into();
            line["reason"] = format!(
                "the workspace sets {ANALYZER_PATH} to {raw}, which wins over the user setting"
            )
            .into();
            line["next"] = "run `dartq ide enable --project --force` and commit the result".into();
        }
    }
    Some(line)
}

/// Saves what is left of `state`, or deletes its file when nothing is.
fn keep(state: &State, paths: &Paths) -> Result<(), String> {
    if !state.entries.is_empty() {
        return state.save(paths);
    }
    match fs::remove_file(&paths.state) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(io_error(&paths.state, &error))
        }
        _ => Ok(()),
    }
}

/// The `integration` status line from the switch's three sources.
fn integration(
    paths: &Paths,
    os: Option<Os>,
    env: Option<&str>,
    global: Option<&str>,
    project: Option<&str>,
) -> serde_json::Value {
    let (enabled, source) = match env.map(str::trim) {
        Some("0") => (serde_json::json!(false), "env"),
        Some("1") => (serde_json::json!(true), "env"),
        Some("shadow") => (serde_json::json!("shadow"), "env"),
        _ => match (
            super::ide_enabled(None, project),
            super::ide_enabled(global, None),
        ) {
            (Some(on), _) => (serde_json::json!(on), "project"),
            (None, Some(on)) => (serde_json::json!(on), "global"),
            (None, None) => (serde_json::json!(false), "default"),
        },
    };
    let trampoline = match fs::read(&paths.trampoline) {
        Ok(bytes) if bytes == super::TRAMPOLINE.as_bytes() => "ok",
        Ok(_) => "outdated",
        Err(_) => "missing",
    };
    let (dartq, dartq_state) = match read(&paths.dartq) {
        Ok(Some(text)) => {
            let path = text.trim().to_owned();
            let state = if check_dartq(Path::new(&path)).is_ok() {
                "ok"
            } else {
                "broken"
            };
            (Some(path), state)
        }
        _ => (None, "missing"),
    };
    serde_json::json!({
        "integration": {
            "enabled": enabled,
            "source": source,
            "trampoline": { "path": paths.trampoline, "state": trampoline },
            "dartq": { "path": dartq, "state": dartq_state },
            "undetected": if os.is_some() {
                serde_json::json!(UNDETECTED)
            } else {
                serde_json::json!(["this platform"])
            },
        }
    })
}

/// `dartq ide status`'s integration lines: the switch and the files
/// behind it, then one line per IDE configuration found, each with the
/// one thing to do next when there is one — and the line of the
/// `workspace` folder's `.vscode/settings.json` when it sets the key, which
/// then wins over the user's. `project` is the `dartq.yaml` governing the
/// working directory.
#[must_use]
pub fn status(
    machine: Option<&Machine>,
    home: &Path,
    workspace: Option<&Path>,
    project: Option<&str>,
) -> Vec<String> {
    let paths = Paths::of(home);
    let global = read(&paths.config).ok().flatten();
    let env = std::env::var("DARTQ_IDE").ok();
    let mut wiring = integration(
        &paths,
        machine.map(|machine| machine.os),
        env.as_deref(),
        global.as_deref(),
        project,
    );
    let mut lines = Vec::new();
    let trampoline = paths.trampoline.to_string_lossy();
    let mut any = false;
    for target in machine.map(detect).unwrap_or_default() {
        let mut line = serde_json::json!({
            "ide": target.name,
            "kind": target.kind.label(),
            "file": target.file,
        });
        if let Some(dart) = target.dart {
            line["dart"] = dart.into();
        }
        match plan(&target, &trampoline, false) {
            Plan::Configured => {
                any = true;
                line["state"] = "configured".into();
                if target.kind == Kind::Jetbrains {
                    line["next"] = "restart the IDE once if it was running when enable ran".into();
                }
            }
            Plan::Skip(reason) => {
                line["state"] = "skipped".into();
                line["reason"] = reason.into();
            }
            Plan::Write { .. } => {
                line["state"] = "not configured".into();
                line["next"] = "run `dartq ide enable`".into();
            }
        }
        lines.push(line.to_string());
    }
    if let Some(line) = workspace.and_then(|root| workspace_line(root, home)) {
        lines.push(line.to_string());
    }
    let integration = &mut wiring["integration"];
    let next = match (
        integration["trampoline"]["state"].as_str(),
        integration["dartq"]["state"].as_str(),
    ) {
        (Some("missing"), _) if any => {
            Some("IDEs point at a missing trampoline and run without dartq: run `dartq ide enable`")
        }
        (Some("outdated"), _) | (_, Some("broken" | "missing")) if any => {
            Some("run `dartq ide enable` to refresh the trampoline and the dartq it runs")
        }
        _ if integration["enabled"] == false && any => {
            Some("ide.enabled is off: `dartq analyze` does not ask the IDE")
        }
        _ => None,
    };
    if let Some(next) = next {
        integration["next"] = next.into();
    }
    lines.insert(0, wiring.to_string());
    lines
}

#[cfg(test)]
mod tests;
