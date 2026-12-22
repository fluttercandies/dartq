//! Which `analysis_server_plugin` a Dart SDK's plugin isolate runs: the
//! server generates a package depending on it with the constraint its
//! `plugin2/generator.dart` writes, and `pub get` on that SDK takes the
//! newest version whose own SDK constraint, and those of the exact
//! `analyzer` and `analyzer_plugin` it pins, admit the SDK. This module
//! applies that rule to pub.dev's version listings; a plugin's own
//! constraints can only pick an older version (the sidecar then refuses
//! an unverified pair at build time).

use std::cmp::Ordering;

use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    release: [u64; 3],
    pre: Vec<String>,
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.split('+').next()?;
        let (release, pre) = match text.split_once('-') {
            Some((release, pre)) => (release, pre.split('.').map(str::to_owned).collect()),
            None => (text, Vec::new()),
        };
        let mut parts = release.split('.').map(str::parse);
        let release = [
            parts.next()?.ok()?,
            parts.next()?.ok()?,
            parts.next()?.ok()?,
        ];
        parts.next().is_none().then_some(Self { release, pre })
    }

    pub fn is_pre(&self) -> bool {
        !self.pre.is_empty()
    }

    fn release_of(release: [u64; 3]) -> Self {
        Self {
            release,
            pre: Vec::new(),
        }
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let [major, minor, patch] = self.release;
        write!(f, "{major}.{minor}.{patch}")?;
        if self.is_pre() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.release
            .cmp(&other.release)
            .then_with(|| match (self.is_pre(), other.is_pre()) {
                (false, false) => Ordering::Equal,
                (false, true) => Ordering::Greater,
                (true, false) => Ordering::Less,
                (true, true) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(a), Ok(b)) => a.cmp(&b),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => a.cmp(b),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// A pub version constraint: `any`, `x.y.z`, `^x.y.z`, or `>=`/`>`/`<=`/`<`
/// bounds separated by spaces.
pub fn allows(constraint: &str, version: &Version) -> Option<bool> {
    let constraint = constraint.trim();
    if constraint == "any" {
        return Some(true);
    }
    if let Some(min) = constraint.strip_prefix('^') {
        let min = Version::parse(min)?;
        let [major, minor, _] = min.release;
        let max = if major > 0 {
            [major + 1, 0, 0]
        } else {
            [0, minor + 1, 0]
        };
        return Some(*version >= min && below(version, &Version::release_of(max)));
    }
    let mut ok = true;
    for bound in constraint.split_whitespace() {
        ok &= if let Some(v) = bound.strip_prefix(">=") {
            *version >= Version::parse(v)?
        } else if let Some(v) = bound.strip_prefix("<=") {
            *version <= Version::parse(v)?
        } else if let Some(v) = bound.strip_prefix('>') {
            *version > Version::parse(v)?
        } else if let Some(v) = bound.strip_prefix('<') {
            below(version, &Version::parse(v)?)
        } else {
            *version == Version::parse(bound)?
        };
    }
    Some(ok)
}

/// pub's `<max`: a pre-release of `max` itself is not below it unless
/// `max` is one.
fn below(version: &Version, max: &Version) -> bool {
    if !max.is_pre() && version.is_pre() && version.release == max.release {
        return false;
    }
    version < max
}

/// One package's listing: (version, SDK constraint, dependencies).
pub struct Listing(Vec<(Version, String, Value)>);

impl Listing {
    pub fn from_json(json: &Value) -> Self {
        let mut versions: Vec<_> = json["versions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let version = Version::parse(entry["version"].as_str()?)?;
                let pubspec = &entry["pubspec"];
                let sdk = pubspec["environment"]["sdk"]
                    .as_str()
                    .unwrap_or("any")
                    .to_owned();
                Some((version, sdk, pubspec["dependencies"].clone()))
            })
            .collect();
        versions.sort_by(|a, b| b.0.cmp(&a.0));
        Self(versions)
    }

    /// The newest stable version within `constraint` on `sdk`, with its
    /// dependencies.
    fn newest(&self, constraint: &str, sdk: &Version) -> Option<(&Version, &Value)> {
        self.0
            .iter()
            .filter(|(version, _, _)| !version.is_pre() || constraint.trim() == version.to_string())
            .find(|(version, sdk_constraint, _)| {
                allows(constraint, version) == Some(true)
                    && allows(sdk_constraint, sdk) == Some(true)
            })
            .map(|(version, _, deps)| (version, deps))
    }
}

pub struct Resolution {
    pub plugin: Version,
    pub analyzer: Version,
    pub analyzer_plugin: Version,
}

/// What the server's generated plugin package constrains: the
/// `analysis_server_plugin` constraint (3.10 on), or exact `analyzer` and
/// `analyzer_plugin` pins (3.9, `analyzer_version.g.dart`).
pub struct Generated<'a> {
    pub plugin: &'a str,
    pub analyzer: Option<&'a str>,
    pub analyzer_plugin: Option<&'a str>,
}

/// The newest `analysis_server_plugin` within the generated constraints
/// whose `analyzer` and `analyzer_plugin` both have a version admitting
/// `sdk` (and the generated pins); pre-releases only when no release
/// resolves, as pub picks them.
///
/// `analyzer` pins `_fe_analyzer_shared` by a caret whose SDK floor moves
/// with it (`shared`): an analyzer whose shared package admits no version
/// on `sdk` does not resolve. Other transitive packages are not consulted;
/// `ide-upstream --dart` runs pub itself.
pub fn resolve(
    generated: &Generated<'_>,
    sdk: &Version,
    plugin: &Listing,
    analyzer: &Listing,
    analyzer_plugin: &Listing,
    shared: &Listing,
) -> Option<Resolution> {
    let candidates = |pre: bool| {
        plugin.0.iter().filter(move |(version, sdk_constraint, _)| {
            version.is_pre() == pre
                && allows(generated.plugin, version) == Some(true)
                && allows(sdk_constraint, sdk) == Some(true)
        })
    };
    let pick = |(version, _, deps): &(Version, String, Value)| {
        let dep = |name: &str, listing: &Listing, pin: Option<&str>| {
            let constraint = deps[name].as_str()?;
            let (found, found_deps) = listing.newest(pin.unwrap_or(constraint), sdk)?;
            if let Some(shared_constraint) = found_deps["_fe_analyzer_shared"].as_str() {
                shared.newest(shared_constraint, sdk)?;
            }
            (allows(constraint, found) == Some(true)).then(|| found.clone())
        };
        Some(Resolution {
            plugin: version.clone(),
            analyzer: dep("analyzer", analyzer, generated.analyzer)?,
            analyzer_plugin: dep(
                "analyzer_plugin",
                analyzer_plugin,
                generated.analyzer_plugin,
            )?,
        })
    };
    candidates(false)
        .find_map(pick)
        .or_else(|| candidates(true).find_map(pick))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).expect(text)
    }

    #[test]
    fn constraints_follow_pub() {
        assert_eq!(allows("^3.13.0", &v("3.14.0-296.0.dev")), Some(true));
        assert_eq!(allows("^3.13.0", &v("3.12.2")), Some(false));
        assert_eq!(allows("^0.3.8", &v("0.3.27")), Some(true));
        assert_eq!(allows("^0.3.8", &v("0.4.0")), Some(false));
        assert_eq!(allows(">=3.3.0 <4.0.0", &v("4.0.0-1.0.dev")), Some(false));
        assert_eq!(allows("14.7.0", &v("14.7.0")), Some(true));
        assert!(v("3.14.0-296.0.dev") < v("3.14.0"));
        assert!(v("3.14.0-296.0.dev") > v("3.14.0-37.0.dev"));
    }

    #[test]
    fn the_newest_admitting_pair_wins() {
        let listing = |rows: &[(&str, &str, &str, &str)]| {
            Listing::from_json(
                &serde_json::json!({"versions": rows.iter().map(|(ver, sdk, a, ap)| {
                serde_json::json!({"version": ver, "pubspec": {"environment": {"sdk": sdk},
                    "dependencies": {"analyzer": a, "analyzer_plugin": ap}}})
            }).collect::<Vec<_>>()}),
            )
        };
        let plugin = listing(&[
            ("0.3.15", "^3.9.0", "13.0.0", "0.14.9"),
            ("0.3.24", "^3.9.0", "14.5.0", "0.14.18"),
        ]);
        let analyzer = listing(&[("13.0.0", "^3.9.0", "", ""), ("14.5.0", "^3.11.0", "", "")]);
        let analyzer_plugin =
            listing(&[("0.14.9", "^3.9.0", "", ""), ("0.14.18", "^3.9.0", "", "")]);
        let generated = Generated {
            plugin: "^0.3.8",
            analyzer: None,
            analyzer_plugin: None,
        };
        let none = listing(&[]);
        let on = |sdk: &str| {
            resolve(
                &generated,
                &v(sdk),
                &plugin,
                &analyzer,
                &analyzer_plugin,
                &none,
            )
            .map(|r| r.plugin)
        };
        assert_eq!(on("3.10.9"), Some(v("0.3.15")));
        assert_eq!(on("3.11.6"), Some(v("0.3.24")));
        let pinned = Generated {
            plugin: "any",
            analyzer: Some("13.0.0"),
            analyzer_plugin: Some("0.14.9"),
        };
        let on = resolve(
            &pinned,
            &v("3.12.2"),
            &plugin,
            &analyzer,
            &analyzer_plugin,
            &none,
        )
        .map(|r| r.plugin);
        assert_eq!(on, Some(v("0.3.15")));
        // analyzer 13.0.0's `_fe_analyzer_shared: ^100.0.0` floors at 3.11.
        let analyzer = Listing::from_json(&serde_json::json!({"versions": [
            {"version": "13.0.0", "pubspec": {"environment": {"sdk": "^3.9.0"}, "dependencies": {"_fe_analyzer_shared": "^100.0.0"}}},
            {"version": "12.1.0", "pubspec": {"environment": {"sdk": "^3.9.0"}, "dependencies": {"_fe_analyzer_shared": "^99.0.0"}}}]}));
        let plugin = listing(&[
            ("0.3.14", "^3.9.0", "12.1.0", "0.14.9"),
            ("0.3.15", "^3.9.0", "13.0.0", "0.14.9"),
        ]);
        let shared = listing(&[("99.0.0", "^3.9.0", "", ""), ("100.0.0", "^3.11.0", "", "")]);
        let on = resolve(
            &generated,
            &v("3.10.9"),
            &plugin,
            &analyzer,
            &analyzer_plugin,
            &shared,
        )
        .map(|r| r.plugin);
        assert_eq!(on, Some(v("0.3.14")));
    }
}
