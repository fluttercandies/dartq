//! Dart SDK metadata: loading, identity, and querying of the `dart:` library
//! surface of a Dart SDK.
//!
//! The single source of truth is the SDK's `lib/libraries.json`. Unlike the
//! analyzer's `FolderBasedDartSdk` — which parses a Dart-source-shaped
//! `libraries.dart` with an embedded Dart parser — dartq consumes the
//! machine-readable `libraries.json`: same public library names, plus the
//! target segments, patch paths, and conditional-import gates the
//! Dart-shaped table lacks.
//!
//! Loading is eager over the small metadata files and lazy over `dart:`
//! source bodies:
//!
//! - [`SdkSnapshot::load`] reads `version`, `revision`, `libraries.json`
//!   (with per-target `include` expansion), and
//!   `lib/_internal/allowed_experiments.json`. An embedder directory (a
//!   `sky_engine` package's `lib/`, carrying `_embedder.yaml`) additionally
//!   installs the analyzer `EmbedderSdk` full-replacement table;
//!   `None` is fully self-sufficient. The root resolves through
//!   [`dart_sdk_root`] first: a Flutter checkout's embedded
//!   `bin/cache/dart-sdk` and a symlinked root load under one canonical
//!   spelling.
//! - [`SdkSnapshot::id`] is the blake3 content hash of the *parsed*
//!   metadata in canonical form, so two SDKs whose metadata parses the same
//!   share one id regardless of JSON layout; raw-file hashes live only in
//!   [`SdkIdentity`] for change detection.
//! - Queries mirror the compiler consumption surface, always scoped to a
//!   target segment: [`SdkSnapshot::uri_to_path`] (including
//!   `dart:lib/part.dart` resolution, with explicit errors instead of
//!   silent `None`s), its structural twin
//!   [`SdkSnapshot::library_to_path`] over the split `(library, part)`
//!   pair, [`SdkSnapshot::target`], and
//!   [`SdkSnapshot::library_support_value`] for the
//!   `dart.library.<name>` environment.
//! - [`AllowedExperiments`] answers the experiment whitelist per SDK
//!   library / package and maps it onto
//!   [`FeatureSet`](dartq_language::FeatureSet) at a given language
//!   version.
//! - [`EXTENSION_FACE_SOURCES`] bundles the `dart:` extension declarations
//!   whose members apply implicitly to receiver types (the enum pair of
//!   `dart:core` today), for the engine's extension-face indexing.
//!
//! Error discipline: where the analyzer silently degrades — a missing
//! library map yields empty analysis and a malformed
//! `allowed_experiments.json` disables every experiment — dartq hard-errors
//! with [`SdkError`], so a crippled SDK can never masquerade as a valid
//! analysis baseline.

#![allow(clippy::semicolon_if_nothing_returned)]
mod extension_faces;
mod flat_libraries;
mod identity;
mod loader;
mod locate;
mod metadata;
mod query;

pub use extension_faces::EXTENSION_FACE_SOURCES;
pub use flat_libraries::FLAT_LIBRARIES;
pub use loader::SdkError;
pub use locate::{dart_of_sdk_root, dart_sdk_root, dart_sdk_root_of_dart};
pub use metadata::{
    AllowedExperiments, DEPRECATED_SDK_LIBRARIES, EmbedderLibraries, IMPLICITLY_IMPORTED_LIBRARIES,
    Importability, SdkIdentity, SdkLibraries, SdkLibrary, SdkSnapshot, TargetLibraries,
    UnknownExperiments,
};
pub use query::{SdkUriError, deprecated_library_message};
