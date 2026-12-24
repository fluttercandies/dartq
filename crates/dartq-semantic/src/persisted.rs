//! The persistence projection of the element model (the M3 facts
//! snapshots): plain-data mirrors of the [`crate::model`] types whose
//! `StringId`s are projected onto indexes into one per-entry string slice.
//!
//! Arena ids are process-local and [`StringId`] has no numeric constructor,
//! so the mirrors carry `u32` slice indexes instead; [`PersistedElements::
//! into_elements`] re-interns the slice in order and every column resolves
//! through the resulting ids. The slice holds each referenced text once —
//! the compact-facts discipline: no token payloads, no source bytes, only
//! the columns the model already holds.
#![allow(clippy::field_reassign_with_default)]

use serde::{Deserialize, Serialize};

use dartq_source::{SourceRange, StringId, StringTable};

use crate::model::{
    Annotation, ArgListId, ArgPool, ArityDecl, ArityViolation, Container, ContainerKind,
    DuplicateDecl, ExtensionFace, FileElements, Formal, Formals, MemberEntry, MemberKind,
    MicroKind, NameMap, RepFormal, TopDecl, Ty,
};
use dartq_types::Variance;

/// The persisted wire code of one type parameter's written variance
/// modifier: `0` = no modifier written (the legacy covariance default), the
/// rest the shared lattice's discriminant (`dartq_types::Variance`:
/// covariant `1`, contravariant `2`, invariant `3`). `Variance::Unrelated`
/// is a computation result, never a declared variance, and folds onto the
/// same `0`. Stable wire values — never renumber.
const fn variance_code(variance: Option<Variance>) -> u8 {
    match variance {
        None | Some(Variance::Unrelated) => 0,
        Some(variance) => variance as u8,
    }
}

/// Decodes a persisted variance wire code. An unknown value (a payload this
/// build does not write) reads as the no-modifier default — the additive
/// direction, never an invented rejection.
const fn variance_from_code(code: u8) -> Option<Variance> {
    match code {
        1 => Some(Variance::Covariant),
        2 => Some(Variance::Contravariant),
        3 => Some(Variance::Invariant),
        _ => None,
    }
}

/// A span projection: `SourceRange`'s two public columns (`SourceRange`
/// itself carries no serde impl and is foreign to every writer of this
/// module).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedRange {
    pub offset: u32,
    pub length: u32,
}

impl PersistedRange {
    /// Projects a source span.
    #[must_use]
    pub const fn of(range: SourceRange) -> Self {
        Self {
            offset: range.offset,
            length: range.length,
        }
    }

    /// Restores the source span.
    #[must_use]
    pub const fn source_range(self) -> SourceRange {
        SourceRange {
            offset: self.offset,
            length: self.length,
        }
    }
}

/// The per-unit element model in payload form. Map columns are entry lists
/// keyed by string-slice index; hash-map iteration order is deterministic
/// (seedless hasher, same key set), so equal models encode equally.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedElements {
    /// The interned texts every `u32` name column indexes.
    pub strings: Vec<String>,
    pub decls: Vec<(u32, PersistedTopDecl)>,
    pub containers: Vec<(u32, PersistedContainer)>,
    /// Container names in declaration order (the exhaustiveness witness
    /// order).
    pub container_order: Vec<u32>,
    /// Top-level names in first-declaration order
    /// (`FileElements::declaration_order`). Additive after the format
    /// shipped; a snapshot of an earlier format is refused as a whole
    /// (the snapshot format moved with it), since a payload without the
    /// order would answer export namespaces in another order.
    #[serde(default)]
    pub decl_order: Vec<u32>,
    pub extension_faces: Vec<PersistedExtensionFace>,
    pub duplicates: Vec<PersistedDuplicate>,
    pub arity_violations: Vec<PersistedArity>,
    /// The top-level const-creation faces (the cross-library
    /// instance-equality face). Additive after the format shipped:
    /// `default` so payloads persisted before the column existed decode
    /// with no faces (the #539 additive-field discipline — the equality
    /// defers exactly as a pre-column binary did).
    #[serde(default)]
    pub const_creations: Vec<(u32, PersistedConstCreation)>,
    /// The unit's `augment` declarations, in source order (the #2784
    /// augmentation verifier's capture face). Additive: `default` so
    /// pre-face payloads decode with no rows.
    #[serde(default)]
    pub augmentations: Vec<PersistedAugment>,
    /// The augmentation-target kind rows, in source order. Additive like
    /// `augmentations`.
    #[serde(default)]
    pub decl_kinds: Vec<PersistedAugTarget>,
    /// The unit's anonymous-method invocations (the anonymous-methods
    /// experiment's capture face). Additive: `default` so pre-face payloads
    /// decode with no rows.
    #[serde(default)]
    pub anon_methods: Vec<PersistedAnonMethod>,
    /// The wildcard `_` duplicate log — rows a pre-`wildcard-variables`
    /// library reports and a ≥3.7 library skips (the capture is
    /// feature-agnostic; the diagnose drain reads the library posture).
    /// Additive like `augmentations`: pre-face payloads decode with no
    /// rows.
    #[serde(default)]
    pub wildcard_duplicates: Vec<PersistedDuplicate>,
    /// The formal-parameter metadata stars of the unit's executables,
    /// keyed by the owner's dot-joined spelling to each formal's star
    /// (the `deprecated_member_use` parameter face). Additive after the
    /// format shipped: `default` so pre-face payloads decode with no
    /// parameter metadata (the #539 additive-field discipline).
    #[serde(default)]
    pub formal_annotations: Vec<(u32, Vec<(u32, Vec<PersistedAnnotation>)>)>,
    /// The constructor and factory metadata stars of the unit's
    /// containers, keyed by container name to `ctor_formals`'s lookup
    /// spelling to the star (the deprecated named-constructor face).
    /// Additive like `formal_annotations`.
    #[serde(default)]
    pub ctor_annotations: Vec<(u32, Vec<(u32, Vec<PersistedAnnotation>)>)>,
    /// The `library` directive's own metadata star — the whole-file
    /// frontier of `element_usage_frontier_detector.dart`'s
    /// `pushElement(_currentLibrary)`. Additive like `formal_annotations`.
    #[serde(default)]
    pub library_annotations: Vec<PersistedAnnotation>,
}

/// One [`crate::model::AnonMethodInvocation`] in payload form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAnonMethod {
    pub punctuation: PersistedRange,
    pub null_aware: bool,
    pub parens: Option<(PersistedRange, PersistedRange)>,
    pub param_count: u16,
    pub first_named: bool,
    pub first_optional: bool,
    pub param_ty: Option<PersistedParamType>,
    pub end: u32,
    pub is_expression: bool,
    pub first_param: Option<PersistedRange>,
}

/// The written parameter type and its anchor span (the
/// `anonymous_method_wrong_parameter_type` row's range), one payload node
/// so the pair cannot diverge.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedParamType {
    pub ty: PersistedTy,
    pub range: PersistedRange,
}

/// One [`crate::model::ConstCreationFace`] in payload form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedConstCreation {
    pub container: u32,
    pub named: Vec<(u32, u32)>,
}

/// The declared-type column. The `Named` arguments ride as nested content
/// (the model's own canonical order), never as pool slots — slots carry
/// interning order and would fork the payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PersistedTy {
    Unknown,
    Null,
    Dynamic,
    /// Additive after the format shipped: a pre-`Never` payload could not
    /// capture the bottom type (no producer existed), so the absent variant
    /// decodes nothing differently (#539 additive-field discipline).
    Never,
    Void,
    Named {
        name: u32,
        nullable: bool,
        /// Additive after the format shipped: `default` so payloads
        /// persisted before the slot existed decode argument-less — exact,
        /// since a pre-slot binary could not capture arguments (the #539
        /// additive-field discipline; the #701 argument slot).
        #[serde(default)]
        args: Vec<PersistedTy>,
    },
    /// A record type: the positional fields then the named `(name, field)`
    /// pairs, content-keyed exactly like `Named` (the #1511 face; a
    /// pre-record payload could not produce the variant, so the additive
    /// arm decodes nothing differently).
    Record {
        nullable: bool,
        positional: Vec<PersistedTy>,
        named: Vec<(u32, PersistedTy)>,
    },
    /// A function type: the nullable flag, the type-parameter count, the
    /// return type, the positional formals, and the named `(name, formal)`
    /// pairs, content-keyed exactly like `Record` (the function-shape
    /// face; a pre-function payload could not produce the variant, so the
    /// additive arm decodes nothing differently).
    Function {
        nullable: bool,
        type_params: u16,
        /// The signature's own type parameters as written (name + bound,
        /// declaration order; the #2878 display column). Additive after
        /// the format shipped: `default` so pre-column payloads decode
        /// count-only — exact, since a pre-column binary could not record
        /// the names (the #539 additive-field discipline; the count-only
        /// identity is preserved, the display under-reports the group as
        /// those binaries rendered it).
        #[serde(default)]
        type_params_named: Vec<(u32, Option<PersistedTy>)>,
        return_ty: Box<PersistedTy>,
        positional: Vec<PersistedTy>,
        named: Vec<(u32, PersistedTy)>,
        /// The required-positional count — the shape's `[...]` boundary,
        /// an identity column. Additive after the format shipped:
        /// `default` so a pre-column payload decodes with the all-required
        /// reading its writer interned (every positional formal required),
        /// never a wrong split.
        #[serde(default)]
        required_positional: Option<u16>,
    },
    /// The oracle's `InvalidType` — a written annotation that resolved to
    /// no type at all. Appended at the END of the enum (the #539 additive
    /// discipline): a pre-`Invalid` payload could not produce the variant
    /// (no producer existed), so the additive arm decodes nothing
    /// differently.
    Invalid,
}

impl Default for PersistedTy {
    /// The additive-field decode default (`PersistedExtensionFace::on_ty`):
    /// a pre-slot payload could not capture the `on` clause's arguments —
    /// `Unknown` suppresses the argument-level gate the field feeds, the
    /// under-report direction.
    fn default() -> Self {
        Self::Unknown
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PersistedMicroKind {
    Class,
    Enum,
    Mixin,
    Extension,
    TypeAlias,
    Prefix,
    TopLevelFn,
    TopLevelVar,
    TypeParam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PersistedMemberKind {
    Method,
    Getter,
    Setter,
    Field,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PersistedContainerKind {
    Class,
    Enum,
    Mixin,
    Extension,
    ExtensionType,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedFormal {
    pub name: u32,
    pub ty: PersistedTy,
    pub required: bool,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the columns existed decode modifier-less and default-less —
    /// exact, since a pre-slot binary captured neither (the #539
    /// additive-field discipline).
    #[serde(default)]
    pub covariant: bool,
    #[serde(default)]
    pub default_value: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedFormals {
    pub positional: Vec<PersistedFormal>,
    pub named: Vec<PersistedFormal>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(clippy::struct_excessive_bools)] // flags mirror the official member modifier set
pub struct PersistedMemberEntry {
    pub kind: PersistedMemberKind,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode as introductions (the #539
    /// additive-field discipline; the member's augmentation-fragment bit —
    /// its own `augment` modifier).
    #[serde(default)]
    pub is_augment: bool,
    pub is_static: bool,
    pub is_abstract: bool,
    pub is_external: bool,
    pub is_final: bool,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode non-const (the #539 additive-field
    /// discipline; the field group's real `const` bit — kept apart from
    /// `is_final`, which conflates `final` and `const`).
    #[serde(default)]
    pub is_const: bool,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode unmarked (the #539 additive-field
    /// discipline; the field's explicit `covariant` keyword — its induced
    /// setter parameter's covariance).
    #[serde(default)]
    pub covariant: bool,
    pub type_params: u16,
    pub type_param_names: Vec<u32>,
    /// The own type parameters' declared bounds, parallel to
    /// `type_param_names`. Additive after the format shipped: a pre-field
    /// payload decodes empty (unbounded).
    #[serde(default)]
    pub type_param_bounds: Vec<PersistedTy>,
    pub var_ty: PersistedTy,
    pub return_ty: PersistedTy,
    pub formals: Option<Box<PersistedFormals>>,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode with no member metadata (the #539
    /// additive-field discipline; the member annotation star).
    #[serde(default)]
    pub annotations: Vec<PersistedAnnotation>,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode span-less (the #539
    /// additive-field discipline; the member's name-token anchor — the
    /// context-row faces resolve through it, and a span-less member degrades
    /// those rows to plain rows).
    #[serde(default)]
    pub name_range: Option<(u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[expect(clippy::struct_excessive_bools)] // flags mirror the official container modifier set
pub struct PersistedContainer {
    pub kind: PersistedContainerKind,
    pub is_abstract: bool,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the fields existed decode with no declared modifier flags
    /// (the #539 additive-field discipline; the #600 class-modifier facts).
    #[serde(default)]
    pub is_base: bool,
    #[serde(default)]
    pub is_final: bool,
    #[serde(default)]
    pub is_interface: bool,
    #[serde(default)]
    pub is_mixin_class: bool,
    /// The named mixin application form (`class X = S with M` or
    /// `mixin class X = S with M`). Additive after the format shipped:
    /// `default` so payloads persisted before the field existed decode
    /// as body declarations (the #539 additive-field discipline).
    #[serde(default)]
    pub is_mixin_application: bool,
    pub superclass: Option<u32>,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode with no claiming-fragment `extends`
    /// fact (the #539 additive-field discipline).
    #[serde(default)]
    pub intro_superclass: bool,
    pub members: Vec<(u32, PersistedMemberEntry)>,
    pub type_params: u16,
    /// The container's type-parameter spellings in declaration order.
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode with no spellings (the consumer's
    /// exact-pairing face falls back to its legacy name-forced rule).
    #[serde(default)]
    pub type_param_names: Vec<u32>,
    /// Each type parameter's declared bound (`Dynamic` for an absent
    /// bound), parallel to `type_param_names`. Additive after the format
    /// shipped: a pre-field payload decodes empty, which every consumer
    /// reads as unbounded — the same answer the pre-field engine gave.
    #[serde(default)]
    pub type_param_bounds: Vec<PersistedTy>,
    /// Each type parameter's written variance modifier, parallel to
    /// `type_param_names` (`variance_code` wire values; `0` = no modifier
    /// written). Additive after the format shipped: a pre-field payload
    /// decodes empty, and the restore pads it back to the names' length with
    /// the legacy code — the additive-default posture (#3903).
    #[serde(default)]
    pub type_param_variances: Vec<u8>,
    pub sealed: bool,
    pub with_clause: Vec<u32>,
    pub implements_clause: Vec<u32>,
    pub on_clause: Vec<u32>,
    /// The written type arguments of each `with`-clause face, parallel to
    /// `with_clause` (each entry the face's argument list in written
    /// order). Additive after the format shipped: `default` so payloads
    /// persisted before the columns existed decode argument-less — the
    /// restore pads them back to the name columns' length with
    /// `ArgListId::EMPTY` (the #539 additive-field discipline; #3847).
    #[serde(default)]
    pub with_clause_args: Vec<Vec<PersistedTy>>,
    /// Each `implements`-clause face's written type arguments, parallel to
    /// `implements_clause`; additive-default like `with_clause_args`.
    #[serde(default)]
    pub implements_clause_args: Vec<Vec<PersistedTy>>,
    /// Each `on`-clause face's written type arguments, parallel to
    /// `on_clause`; additive-default like `with_clause_args`.
    #[serde(default)]
    pub on_clause_args: Vec<Vec<PersistedTy>>,
    /// The superclass head's written type arguments (`extends S<int>`);
    /// additive-default decodes older payloads with no arguments.
    #[serde(default)]
    pub superclass_args: Vec<PersistedTy>,
    pub header_residue: Vec<u32>,
    pub primary_formals: Vec<PersistedRepFormal>,
    pub enum_constants: Vec<u32>,
    pub constructors: Vec<u32>,
    pub has_unnamed_constructor: bool,
    /// Some declared constructor carries `const` (the const-creation faces'
    /// resolved-container fact). `default` decodes older payloads as
    /// `false`; the facts-shape bump keeps such payloads from ever being
    /// served.
    #[serde(default)]
    pub has_const_constructor: bool,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode with no constructor formals (the
    /// #539 additive-field discipline).
    #[serde(default)]
    pub ctor_formals: Vec<(u32, Box<PersistedFormals>)>,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode with no factory formals (the #539
    /// additive-field discipline; the #2687 factory lane).
    #[serde(default)]
    pub factory_formals: Vec<(u32, Box<PersistedFormals>)>,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode with no declaration metadata (the
    /// #539 additive-field discipline; the #705 annotation substrate).
    #[serde(default)]
    pub annotations: Vec<PersistedAnnotation>,
}

/// One declaration annotation in payload form: the dot-joined name id, the
/// annotation's own span (`@` through the name's last segment), and the
/// argument group's interned source text when one parsed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAnnotation {
    pub name: u32,
    pub offset: u32,
    pub length: u32,
    /// Additive after the format shipped: `None` so payloads persisted
    /// before the field existed decode argument-less (the #539
    /// additive-field discipline).
    #[serde(default)]
    pub args_text: Option<u32>,
}

/// One extension application face in payload form (the implicit-application
/// candidates of the unit, declaration order).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedExtensionFace {
    pub name: Option<u32>,
    pub on_type: Option<u32>,
    /// Additive after the format shipped (the #539 discipline): the `on`
    /// type was written nullable — the applicability/specificity split
    /// reads it.
    #[serde(default)]
    pub on_type_nullable: bool,
    /// Additive after the format shipped (the #539 discipline): the `on`
    /// clause's full type with its argument list — the applicability
    /// gate's argument-level comparison. A pre-slot payload decodes to
    /// `Unknown`, the argument-less direction the gate already suppresses
    /// on.
    #[serde(default)]
    pub on_ty: PersistedTy,
    /// Additive after the format shipped: the extension's own
    /// type-parameter spellings (`on List<T>` keeps `[T]`) — an `on`
    /// argument naming one instantiates against the receiver rather than
    /// comparing concretely.
    #[serde(default)]
    pub type_param_names: Vec<u32>,
    /// Additive after the format shipped: each parameter's declared bound,
    /// parallel to `type_param_names` — the applicability gate's bound
    /// check and the specificity step's instantiate-to-bounds tail. A
    /// pre-slot payload decodes empty (no bound consumer existed), and a
    /// shorter column reads as `Dynamic` past its end — the unbounded
    /// direction both consumers already suppress on (the #539
    /// additive-field discipline).
    #[serde(default)]
    pub type_param_bounds: Vec<PersistedTy>,
    pub members: Vec<(u32, PersistedMemberEntry)>,
    /// The declaration's metadata star, in written order (the
    /// extension-application member-use face). Additive after the format
    /// shipped: `default` so pre-field payloads decode star-less (the
    /// #539 additive-field discipline).
    #[serde(default)]
    pub annotations: Vec<PersistedAnnotation>,
}

/// One extension-type representation formal in payload form.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedRepFormal {
    pub name: u32,
    pub ty: PersistedTy,
    pub required: bool,
    pub name_offset: u32,
    pub name_length: u32,
    /// Additive after the format shipped (the #539 discipline): the
    /// embedded formal's modifier bit and default-value text.
    #[serde(default)]
    pub covariant: bool,
    #[serde(default)]
    pub default_value: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedTopDecl {
    pub kind: PersistedMicroKind,
    pub type_params: u16,
    /// Additive after the format shipped: the declaration's own
    /// type-parameter spellings, in declaration order — a type alias only
    /// (`typedef P<T> = ...` keeps `[T]`); the use-site written arguments
    /// substitute into the captured right-hand side positionally against
    /// this list. A pre-slot payload decodes empty, so a parameterized
    /// alias's use-site substitution zips shorter and the RHS leaves keep
    /// their written spellings — the under-report direction the pre-slot
    /// model already answered with (the #539 additive-field discipline).
    #[serde(default)]
    pub type_param_names: Vec<u32>,
    pub var_ty: PersistedTy,
    pub return_ty: PersistedTy,
    pub formals: Option<Box<PersistedFormals>>,
    /// The declaration's metadata star, in written order. Additive after
    /// the format shipped: `default` so payloads persisted before the
    /// field existed decode with no metadata (the #539 additive-field
    /// discipline; the top-level member-use reporter face).
    #[serde(default)]
    pub annotations: Vec<PersistedAnnotation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PersistedArityViolation {
    Operator {
        name: u32,
        expected: u16,
        found: u16,
    },
    OperatorMinus {
        found: u16,
    },
    Setter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedArity {
    pub violation: PersistedArityViolation,
    pub range: PersistedRange,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedDuplicate {
    pub name: u32,
    pub range: PersistedRange,
    /// Both colliding claims were `this.x` formals, so the row renders
    /// `duplicate_field_formal_parameter`. Additive after the format
    /// shipped: `default` so payloads persisted before the column existed
    /// decode as the plain `duplicate_definition` row (the #539 additive-
    /// field discipline; without it a warm-start replay would re-emit the
    /// old code while a cold fold emits the new one).
    #[serde(default)]
    pub field_formal: bool,
}

/// The `augment` declaration family's mirrors (the #2784 augmentation
/// verifier's capture face): plain-data projections of
/// `crate::model::AugmentDecl` / `AugTarget`. Additive columns (`default`
/// on the element payload) so payloads persisted before the face existed
/// decode with no rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PersistedAugKind {
    Class,
    Mixin,
    Enum,
    Extension,
    ExtensionType,
    TopLevelVar,
    Function,
    Getter,
    Setter,
    Method,
    Field,
    Constructor,
    TypeAlias,
}

impl PersistedAugKind {
    fn of(kind: crate::model::AugKind) -> Self {
        match kind {
            crate::model::AugKind::Class => Self::Class,
            crate::model::AugKind::Mixin => Self::Mixin,
            crate::model::AugKind::Enum => Self::Enum,
            crate::model::AugKind::Extension => Self::Extension,
            crate::model::AugKind::ExtensionType => Self::ExtensionType,
            crate::model::AugKind::TopLevelVar => Self::TopLevelVar,
            crate::model::AugKind::Function => Self::Function,
            crate::model::AugKind::Getter => Self::Getter,
            crate::model::AugKind::Setter => Self::Setter,
            crate::model::AugKind::Method => Self::Method,
            crate::model::AugKind::Field => Self::Field,
            crate::model::AugKind::Constructor => Self::Constructor,
            crate::model::AugKind::TypeAlias => Self::TypeAlias,
        }
    }
}

impl From<PersistedAugKind> for crate::model::AugKind {
    fn from(kind: PersistedAugKind) -> Self {
        match kind {
            PersistedAugKind::Class => Self::Class,
            PersistedAugKind::Mixin => Self::Mixin,
            PersistedAugKind::Enum => Self::Enum,
            PersistedAugKind::Extension => Self::Extension,
            PersistedAugKind::ExtensionType => Self::ExtensionType,
            PersistedAugKind::TopLevelVar => Self::TopLevelVar,
            PersistedAugKind::Function => Self::Function,
            PersistedAugKind::Getter => Self::Getter,
            PersistedAugKind::Setter => Self::Setter,
            PersistedAugKind::Method => Self::Method,
            PersistedAugKind::Field => Self::Field,
            PersistedAugKind::Constructor => Self::Constructor,
            PersistedAugKind::TypeAlias => Self::TypeAlias,
        }
    }
}

/// The header modifiers an `augment` declaration wrote, each with its own
/// token span.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAugmentModifiers {
    pub abstract_kw: Option<PersistedRange>,
    pub base_kw: Option<PersistedRange>,
    pub final_kw: Option<PersistedRange>,
    pub interface_kw: Option<PersistedRange>,
    pub sealed_kw: Option<PersistedRange>,
    pub mixin_kw: Option<PersistedRange>,
}

impl PersistedAugmentModifiers {
    fn of(m: &crate::model::AugmentModifiers) -> Self {
        Self {
            abstract_kw: m.abstract_kw.map(PersistedRange::of),
            base_kw: m.base_kw.map(PersistedRange::of),
            final_kw: m.final_kw.map(PersistedRange::of),
            interface_kw: m.interface_kw.map(PersistedRange::of),
            sealed_kw: m.sealed_kw.map(PersistedRange::of),
            mixin_kw: m.mixin_kw.map(PersistedRange::of),
        }
    }
}

impl From<PersistedAugmentModifiers> for crate::model::AugmentModifiers {
    fn from(m: PersistedAugmentModifiers) -> Self {
        Self {
            abstract_kw: m.abstract_kw.map(PersistedRange::source_range),
            base_kw: m.base_kw.map(PersistedRange::source_range),
            final_kw: m.final_kw.map(PersistedRange::source_range),
            interface_kw: m.interface_kw.map(PersistedRange::source_range),
            sealed_kw: m.sealed_kw.map(PersistedRange::source_range),
            mixin_kw: m.mixin_kw.map(PersistedRange::source_range),
        }
    }
}

/// One formal parameter of an `augment` declaration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAugmentFormal {
    pub name: Option<u32>,
    pub name_range: PersistedRange,
    pub full_range: PersistedRange,
    pub ty: Option<PersistedTy>,
    pub ty_range: Option<PersistedRange>,
    pub required_positional: bool,
    pub optional_positional: bool,
    pub named: bool,
    pub covariant_kw: Option<PersistedRange>,
    pub required_kw: Option<PersistedRange>,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode default-less (the #539
    /// additive-field discipline; the `=`/`:` separator's span — the
    /// `default_value_already_specified_in_augmentation_chain` anchor and
    /// the preceding-fragment `constantInitializer` marker).
    #[serde(default)]
    pub default_separator: Option<PersistedRange>,
}

/// One type parameter of an `augment` declaration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAugmentTypeParam {
    pub name: u32,
    pub name_range: PersistedRange,
    pub bound: Option<(PersistedTy, PersistedRange)>,
}

/// One `augment` declaration of the unit, in source order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAugment {
    pub kind: PersistedAugKind,
    pub name: u32,
    pub display_name: u32,
    pub name_range: PersistedRange,
    pub augment_kw: PersistedRange,
    pub container: Option<u32>,
    pub is_static: bool,
    pub is_final: bool,
    pub modifiers: PersistedAugmentModifiers,
    pub extends_kw: Option<PersistedRange>,
    pub type_params: Vec<PersistedAugmentTypeParam>,
    pub type_params_close: Option<PersistedRange>,
    pub return_ty: Option<PersistedTy>,
    pub return_ty_range: Option<PersistedRange>,
    pub formals: Vec<PersistedAugmentFormal>,
    pub parens: Option<(PersistedRange, PersistedRange)>,
    pub group_open: Option<PersistedRange>,
    pub const_kw: Option<PersistedRange>,
    pub factory_kw: Option<PersistedRange>,
    /// The fragment's completeness bit (`*FragmentImpl.isComplete`) — feeds
    /// the `declaration_already_complete` chain walk.
    pub is_complete: bool,
}

/// One augmentation-target kind row (the verifier's introductory-declaration
/// identity facts).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedAugTarget {
    pub container: Option<u32>,
    pub name: u32,
    pub kind: PersistedAugKind,
    pub is_final: bool,
    pub is_mixin_application: bool,
    pub is_const: bool,
    pub is_factory: bool,
    /// The intro fragment's completeness bit (`*FragmentImpl.isComplete`) —
    /// the `declaration_already_complete` chain walk.
    pub is_complete: bool,
    /// The constructor head's `errorRange` (`AugTarget::head_range`).
    pub head_range: Option<PersistedRange>,
    /// Additive after the format shipped: `default` so payloads persisted
    /// before the field existed decode span-less — the intro-side
    /// completeness walks skip a span-less row rather than anchor at a
    /// sentinel (the #539 additive-field discipline;
    /// `AugTarget::name_range`, `None` decodes to
    /// `AugTarget::MISSING_NAME_RANGE`).
    #[serde(default)]
    pub name_range: Option<(u32, u32)>,
}

/// The per-entry string slice under construction: every referenced
/// `StringId` gets one slot, first-use ordered.
struct Slice<'a> {
    strings: &'a StringTable,
    values: Vec<String>,
    at: rustc_hash::FxHashMap<StringId, u32>,
    /// The unit's argument pool: `Named` columns resolve their slots to
    /// nested content through it.
    type_args: &'a ArgPool,
}

impl<'a> Slice<'a> {
    fn new(strings: &'a StringTable, type_args: &'a ArgPool) -> Self {
        Self {
            strings,
            values: Vec::new(),
            at: rustc_hash::FxHashMap::default(),
            type_args,
        }
    }

    #[expect(clippy::cast_possible_truncation)] // span arithmetic narrows under the scanner u32 offset cap
    fn id(&mut self, id: StringId) -> u32 {
        if let Some(&at) = self.at.get(&id) {
            return at;
        }
        self.values.push(self.strings.resolve(id).to_owned());
        let at = self.values.len() as u32 - 1;
        self.at.insert(id, at);
        at
    }

    fn ids(&mut self, ids: &[StringId]) -> Vec<u32> {
        ids.iter().map(|&id| self.id(id)).collect()
    }

    /// One interned argument list as a payload row (each argument through
    /// [`Slice::ty`]).
    fn args(&mut self, list: ArgListId) -> Vec<PersistedTy> {
        let args = self.type_args.get(list).to_vec();
        args.iter().map(|ty| self.ty(ty)).collect()
    }

    /// A clause's parallel written-args column (each face's list through
    /// [`Slice::args`], parallel to the name column beside it).
    fn args_column(&mut self, column: &[ArgListId]) -> Vec<Vec<PersistedTy>> {
        column.iter().map(|&list| self.args(list)).collect()
    }

    fn ty(&mut self, ty: &Ty) -> PersistedTy {
        match *ty {
            Ty::Invalid => PersistedTy::Invalid,
            Ty::Unknown => PersistedTy::Unknown,
            Ty::Null => PersistedTy::Null,
            Ty::Dynamic => PersistedTy::Dynamic,
            Ty::Never => PersistedTy::Never,
            Ty::Void => PersistedTy::Void,
            Ty::Named {
                name,
                nullable,
                args,
            } => {
                let args = self.type_args.get(args).to_vec();
                PersistedTy::Named {
                    name: self.id(name),
                    nullable,
                    args: args.iter().map(|arg| self.ty(arg)).collect(),
                }
            }
            Ty::Record { shape, nullable } => {
                // The shape interns its named set sorted by the producer's
                // StringId — canonical per producer universe, not byte-stable
                // across producers (intern order varies by run). Decode
                // re-interns canonically, so identity survives: a differently
                // ordered payload costs a spurious cache miss, never a wrong hit.
                let (positional, named) = {
                    let shape = self.type_args.record_shape(shape);
                    (
                        shape.positional.to_vec(),
                        shape
                            .named
                            .iter()
                            .map(|(n, t)| (*n, *t))
                            .collect::<Vec<_>>(),
                    )
                };
                PersistedTy::Record {
                    nullable,
                    positional: positional.iter().map(|ty| self.ty(ty)).collect(),
                    named: named
                        .into_iter()
                        .map(|(name, ty)| (self.id(name), self.ty(&ty)))
                        .collect(),
                }
            }
            Ty::Function { shape, nullable } => {
                // The shape interns its named set sorted by the producer's
                // StringId — canonical per producer universe, not byte-stable
                // across producers (intern order varies by run). Decode
                // re-interns canonically, so identity survives: a differently
                // ordered payload costs a spurious cache miss, never a wrong hit.
                let (
                    type_params,
                    type_params_named,
                    return_ty,
                    required_positional,
                    positional,
                    named,
                ) = {
                    let shape = self.type_args.function_shape(shape);
                    (
                        shape.type_params,
                        shape
                            .type_params_named
                            .iter()
                            .map(|(n, b)| (*n, *b))
                            .collect::<Vec<_>>(),
                        shape.return_ty,
                        shape.required_positional,
                        shape.positional.to_vec(),
                        shape
                            .named
                            .iter()
                            .map(|(n, t)| (*n, *t))
                            .collect::<Vec<_>>(),
                    )
                };
                PersistedTy::Function {
                    nullable,
                    type_params,
                    type_params_named: type_params_named
                        .iter()
                        .map(|(name, bound)| (self.id(*name), bound.map(|b| self.ty(&b))))
                        .collect(),
                    return_ty: Box::new(self.ty(&return_ty)),
                    positional: positional.iter().map(|ty| self.ty(ty)).collect(),
                    named: named
                        .into_iter()
                        .map(|(name, ty)| (self.id(name), self.ty(&ty)))
                        .collect(),
                    required_positional: Some(required_positional),
                }
            }
        }
    }

    fn formals(&mut self, formals: &Formals) -> PersistedFormals {
        PersistedFormals {
            positional: formals.positional.iter().map(|f| self.formal(f)).collect(),
            named: formals.named.iter().map(|f| self.formal(f)).collect(),
        }
    }

    fn formal(&mut self, formal: &Formal) -> PersistedFormal {
        PersistedFormal {
            name: self.id(formal.name),
            ty: self.ty(&formal.ty),
            required: formal.required,
            covariant: formal.covariant,
            default_value: formal.default_value.map(|text| self.id(text)),
        }
    }

    /// One annotation star (a container's or a member's) in written order.
    fn annotations(&mut self, annotations: &[Annotation]) -> Vec<PersistedAnnotation> {
        annotations
            .iter()
            .map(|annotation| PersistedAnnotation {
                name: self.id(annotation.name),
                offset: annotation.range.offset,
                length: annotation.range.length,
                args_text: annotation.args_text.map(|text| self.id(text)),
            })
            .collect()
    }

    fn member(&mut self, entry: &MemberEntry) -> PersistedMemberEntry {
        PersistedMemberEntry {
            kind: match entry.kind {
                MemberKind::Method => PersistedMemberKind::Method,
                MemberKind::Getter => PersistedMemberKind::Getter,
                MemberKind::Setter => PersistedMemberKind::Setter,
                MemberKind::Field => PersistedMemberKind::Field,
            },
            is_augment: entry.is_augment,
            is_static: entry.is_static,
            is_abstract: entry.is_abstract,
            is_external: entry.is_external,
            is_final: entry.is_final,
            is_const: entry.is_const,
            covariant: entry.covariant,
            type_params: entry.type_params,
            type_param_names: self.ids(&entry.type_param_names),
            type_param_bounds: entry
                .type_param_bounds
                .iter()
                .map(|bound| self.ty(bound))
                .collect(),
            var_ty: self.ty(&entry.var_ty),
            return_ty: self.ty(&entry.return_ty),
            formals: entry
                .formals
                .as_ref()
                .map(|formals| Box::new(self.formals(formals))),
            annotations: self.annotations(&entry.annotations),
            name_range: (entry.name_range.offset != u32::MAX)
                .then_some((entry.name_range.offset, entry.name_range.length)),
        }
    }
}

impl PersistedElements {
    /// Projects a captured element model onto the payload form, resolving
    /// every name through `strings`.
    #[must_use]
    pub fn of(elements: &FileElements, strings: &StringTable) -> Self {
        let mut s = Slice::new(strings, &elements.type_args);
        let decls = elements
            .decls
            .iter()
            .map(|(name, decl)| (s.id(*name), PersistedTopDecl::of(decl, &mut s)))
            .collect();
        let containers = elements
            .containers
            .iter()
            .map(|(name, container)| (s.id(*name), PersistedContainer::of(container, &mut s)))
            .collect();
        let container_order = s.ids(&elements.container_order);
        let decl_order = s.ids(&elements.decl_order);
        let extension_faces = elements
            .extension_faces
            .iter()
            .map(|face| PersistedExtensionFace {
                name: face.name.map(|name| s.id(name)),
                on_type: face.on_type.map(|name| s.id(name)),
                on_type_nullable: face.on_type_nullable,
                on_ty: s.ty(&face.on_ty),
                type_param_names: s.ids(&face.type_param_names),
                type_param_bounds: face
                    .type_param_bounds
                    .iter()
                    .map(|bound| s.ty(bound))
                    .collect(),
                members: face
                    .members
                    .iter()
                    .map(|(name, entry)| (s.id(*name), s.member(entry)))
                    .collect(),
                annotations: s.annotations(&face.annotations),
            })
            .collect();
        let duplicates = elements
            .duplicates
            .iter()
            .map(|duplicate| PersistedDuplicate {
                name: s.id(duplicate.name),
                range: PersistedRange::of(duplicate.range),
                field_formal: duplicate.field_formal,
            })
            .collect();
        let arity_violations = elements
            .arity_violations
            .iter()
            .map(|arity| PersistedArity {
                violation: match arity.violation {
                    ArityViolation::Operator {
                        name,
                        expected,
                        found,
                    } => PersistedArityViolation::Operator {
                        name: s.id(name),
                        expected,
                        found,
                    },
                    ArityViolation::OperatorMinus { found } => {
                        PersistedArityViolation::OperatorMinus { found }
                    }
                    ArityViolation::Setter => PersistedArityViolation::Setter,
                },
                range: PersistedRange::of(arity.range),
            })
            .collect();
        let const_creations = elements
            .const_creations
            .iter()
            .map(|(name, face)| {
                (
                    s.id(*name),
                    PersistedConstCreation {
                        container: s.id(face.container),
                        named: face
                            .named
                            .iter()
                            .map(|(label, value)| (s.id(*label), s.id(*value)))
                            .collect(),
                    },
                )
            })
            .collect();
        let augmentations = elements
            .augmentations
            .iter()
            .map(|aug| PersistedAugment {
                kind: PersistedAugKind::of(aug.kind),
                name: s.id(aug.name),
                display_name: s.id(aug.display_name),
                name_range: PersistedRange::of(aug.name_range),
                augment_kw: PersistedRange::of(aug.augment_kw),
                container: aug.container.map(|name| s.id(name)),
                is_static: aug.is_static,
                is_final: aug.is_final,
                modifiers: PersistedAugmentModifiers::of(&aug.modifiers),
                extends_kw: aug.extends_kw.map(PersistedRange::of),
                type_params: aug
                    .type_params
                    .iter()
                    .map(|p| PersistedAugmentTypeParam {
                        name: s.id(p.name),
                        name_range: PersistedRange::of(p.name_range),
                        bound: p
                            .bound
                            .map(|(ty, range)| (s.ty(&ty), PersistedRange::of(range))),
                    })
                    .collect(),
                type_params_close: aug.type_params_close.map(PersistedRange::of),
                return_ty: aug.return_ty.map(|ty| s.ty(&ty)),
                return_ty_range: aug.return_ty_range.map(PersistedRange::of),
                formals: aug
                    .formals
                    .iter()
                    .map(|f| PersistedAugmentFormal {
                        name: f.name.map(|name| s.id(name)),
                        name_range: PersistedRange::of(f.name_range),
                        full_range: PersistedRange::of(f.full_range),
                        ty: f.ty.map(|ty| s.ty(&ty)),
                        ty_range: f.ty_range.map(PersistedRange::of),
                        required_positional: f.required_positional,
                        optional_positional: f.optional_positional,
                        named: f.named,
                        covariant_kw: f.covariant_kw.map(PersistedRange::of),
                        required_kw: f.required_kw.map(PersistedRange::of),
                        default_separator: f.default_separator.map(PersistedRange::of),
                    })
                    .collect(),
                parens: aug
                    .parens
                    .map(|(open, close)| (PersistedRange::of(open), PersistedRange::of(close))),
                group_open: aug.group_open.map(PersistedRange::of),
                const_kw: aug.const_kw.map(PersistedRange::of),
                factory_kw: aug.factory_kw.map(PersistedRange::of),
                is_complete: aug.is_complete,
            })
            .collect();
        let decl_kinds = elements
            .decl_kinds
            .iter()
            .map(|target| PersistedAugTarget {
                container: target.container.map(|name| s.id(name)),
                name: s.id(target.name),
                kind: PersistedAugKind::of(target.kind),
                is_final: target.is_final,
                is_mixin_application: target.is_mixin_application,
                is_const: target.is_const,
                is_factory: target.is_factory,
                is_complete: target.is_complete,
                head_range: target.head_range.map(PersistedRange::of),
                name_range: (target.name_range.offset != u32::MAX)
                    .then_some((target.name_range.offset, target.name_range.length)),
            })
            .collect();
        let anon_methods = elements
            .anon_methods
            .iter()
            .map(|entry| PersistedAnonMethod {
                punctuation: PersistedRange::of(entry.punctuation),
                null_aware: entry.null_aware,
                parens: entry
                    .parens
                    .map(|(open, close)| (PersistedRange::of(open), PersistedRange::of(close))),
                param_count: entry.param_count,
                first_named: entry.first_named,
                first_optional: entry.first_optional,
                param_ty: entry.param_ty.map(|(ty, range)| PersistedParamType {
                    ty: s.ty(&ty),
                    range: PersistedRange::of(range),
                }),
                end: entry.end,
                is_expression: entry.is_expression,
                first_param: entry.first_param.map(PersistedRange::of),
            })
            .collect();
        let wildcard_duplicates = elements
            .wildcard_duplicates
            .iter()
            .map(|duplicate| PersistedDuplicate {
                name: s.id(duplicate.name),
                range: PersistedRange::of(duplicate.range),
                field_formal: duplicate.field_formal,
            })
            .collect();
        let formal_annotations = elements
            .formal_annotations
            .iter()
            .map(|(owner, formals)| {
                (
                    s.id(*owner),
                    formals
                        .iter()
                        .map(|(formal, star)| (s.id(*formal), s.annotations(star)))
                        .collect(),
                )
            })
            .collect();
        let ctor_annotations = elements
            .ctor_annotations
            .iter()
            .map(|(container, keys)| {
                (
                    s.id(*container),
                    keys.iter()
                        .map(|(key, star)| (s.id(*key), s.annotations(star)))
                        .collect(),
                )
            })
            .collect();
        let library_annotations = s.annotations(&elements.library_annotations);
        Self {
            strings: s.values,
            decls,
            containers,
            container_order,
            decl_order,
            extension_faces,
            duplicates,
            arity_violations,
            const_creations,
            augmentations,
            decl_kinds,
            anon_methods,
            wildcard_duplicates,
            formal_annotations,
            ctor_annotations,
            library_annotations,
        }
    }

    /// Restores the element model, interning the string slice into `strings`
    /// in order; every name column resolves through the interned ids. The
    /// `Named` argument columns re-intern into the model's fresh pool, so
    /// equal contents land on equal slots regardless of payload order.
    #[must_use]
    pub fn into_elements(self, strings: &StringTable) -> FileElements {
        let ids: Vec<StringId> = self
            .strings
            .iter()
            .map(|text| strings.intern(text))
            .collect();
        let at_name = |at: u32| ids[at as usize];
        let mut type_args = ArgPool::default();
        FileElements {
            decls: self
                .decls
                .into_iter()
                .map(|(at, decl)| (at_name(at), decl.into_top_decl(&ids, &mut type_args)))
                .collect(),
            const_creations: self
                .const_creations
                .into_iter()
                .map(|(at, face)| {
                    (
                        at_name(at),
                        crate::model::ConstCreationFace {
                            container: at_name(face.container),
                            named: face
                                .named
                                .into_iter()
                                .map(|(label, value)| (at_name(label), at_name(value)))
                                .collect(),
                        },
                    )
                })
                .collect(),
            containers: self
                .containers
                .into_iter()
                .map(|(at, container)| {
                    (at_name(at), container.into_container(&ids, &mut type_args))
                })
                .collect(),
            container_order: self.container_order.iter().map(|&at| at_name(at)).collect(),
            decl_order: self.decl_order.iter().map(|&at| at_name(at)).collect(),
            extension_faces: self
                .extension_faces
                .into_iter()
                .map(|face| ExtensionFace {
                    name: face.name.map(at_name),
                    on_type: face.on_type.map(at_name),
                    on_type_nullable: face.on_type_nullable,
                    on_ty: into_ty(face.on_ty, &ids, &mut type_args),
                    type_param_names: face.type_param_names.into_iter().map(&at_name).collect(),
                    type_param_bounds: face
                        .type_param_bounds
                        .into_iter()
                        .map(|bound| into_ty(bound, &ids, &mut type_args))
                        .collect(),
                    members: face
                        .members
                        .into_iter()
                        .map(|(at, entry)| {
                            (at_name(at), entry.into_member_entry(&ids, &mut type_args))
                        })
                        .collect(),
                    annotations: face
                        .annotations
                        .into_iter()
                        .map(|annotation| into_annotation(annotation, &ids))
                        .collect(),
                })
                .collect(),
            duplicates: self
                .duplicates
                .iter()
                .map(|duplicate| DuplicateDecl {
                    name: at_name(duplicate.name),
                    range: duplicate.range.source_range(),
                    field_formal: duplicate.field_formal,
                })
                .collect(),
            arity_violations: self
                .arity_violations
                .iter()
                .map(|arity| ArityDecl {
                    violation: match arity.violation {
                        PersistedArityViolation::Operator {
                            name,
                            expected,
                            found,
                        } => ArityViolation::Operator {
                            name: at_name(name),
                            expected,
                            found,
                        },
                        PersistedArityViolation::OperatorMinus { found } => {
                            ArityViolation::OperatorMinus { found }
                        }
                        PersistedArityViolation::Setter => ArityViolation::Setter,
                    },
                    range: arity.range.source_range(),
                })
                .collect(),
            augmentations: self
                .augmentations
                .iter()
                .map(|aug| crate::model::AugmentDecl {
                    kind: aug.kind.into(),
                    name: at_name(aug.name),
                    display_name: at_name(aug.display_name),
                    name_range: aug.name_range.source_range(),
                    augment_kw: aug.augment_kw.source_range(),
                    container: aug.container.map(at_name),
                    is_static: aug.is_static,
                    is_final: aug.is_final,
                    modifiers: aug.modifiers.into(),
                    extends_kw: aug.extends_kw.map(PersistedRange::source_range),
                    type_params: aug
                        .type_params
                        .iter()
                        .map(|p| crate::model::AugmentTypeParam {
                            name: at_name(p.name),
                            name_range: p.name_range.source_range(),
                            bound: p.bound.clone().map(|(ty, range)| {
                                (into_ty(ty, &ids, &mut type_args), range.source_range())
                            }),
                        })
                        .collect(),
                    type_params_close: aug.type_params_close.map(PersistedRange::source_range),
                    return_ty: aug
                        .return_ty
                        .clone()
                        .map(|ty| into_ty(ty, &ids, &mut type_args)),
                    return_ty_range: aug.return_ty_range.map(PersistedRange::source_range),
                    formals: aug
                        .formals
                        .iter()
                        .map(|f| crate::model::AugmentFormal {
                            name: f.name.map(at_name),
                            name_range: f.name_range.source_range(),
                            full_range: f.full_range.source_range(),
                            ty: f.ty.clone().map(|ty| into_ty(ty, &ids, &mut type_args)),
                            ty_range: f.ty_range.map(PersistedRange::source_range),
                            required_positional: f.required_positional,
                            optional_positional: f.optional_positional,
                            named: f.named,
                            covariant_kw: f.covariant_kw.map(PersistedRange::source_range),
                            required_kw: f.required_kw.map(PersistedRange::source_range),
                            default_separator: f
                                .default_separator
                                .map(PersistedRange::source_range),
                        })
                        .collect(),
                    parens: aug
                        .parens
                        .map(|(open, close)| (open.source_range(), close.source_range())),
                    group_open: aug.group_open.map(PersistedRange::source_range),
                    const_kw: aug.const_kw.map(PersistedRange::source_range),
                    factory_kw: aug.factory_kw.map(PersistedRange::source_range),
                    is_complete: aug.is_complete,
                })
                .collect(),
            decl_kinds: self
                .decl_kinds
                .iter()
                .map(|target| crate::model::AugTarget {
                    container: target.container.map(at_name),
                    name: at_name(target.name),
                    kind: target.kind.into(),
                    is_final: target.is_final,
                    is_mixin_application: target.is_mixin_application,
                    is_const: target.is_const,
                    is_factory: target.is_factory,
                    is_complete: target.is_complete,
                    head_range: target.head_range.map(PersistedRange::source_range),
                    name_range: target.name_range.map_or(
                        crate::model::AugTarget::MISSING_NAME_RANGE,
                        |(offset, length)| SourceRange { offset, length },
                    ),
                })
                .collect(),
            anon_methods: self
                .anon_methods
                .iter()
                .map(|entry| crate::model::AnonMethodInvocation {
                    punctuation: entry.punctuation.source_range(),
                    null_aware: entry.null_aware,
                    parens: entry
                        .parens
                        .map(|(open, close)| (open.source_range(), close.source_range())),
                    param_count: entry.param_count,
                    first_named: entry.first_named,
                    first_optional: entry.first_optional,
                    param_ty: entry.param_ty.as_ref().map(|param| {
                        (
                            into_ty(param.ty.clone(), &ids, &mut type_args),
                            param.range.source_range(),
                        )
                    }),
                    end: entry.end,
                    is_expression: entry.is_expression,
                    first_param: entry.first_param.map(PersistedRange::source_range),
                })
                .collect(),
            wildcard_duplicates: self
                .wildcard_duplicates
                .iter()
                .map(|duplicate| DuplicateDecl {
                    name: at_name(duplicate.name),
                    range: duplicate.range.source_range(),
                    field_formal: duplicate.field_formal,
                })
                .collect(),
            formal_annotations: self
                .formal_annotations
                .into_iter()
                .map(|(owner, formals)| {
                    (
                        at_name(owner),
                        formals
                            .into_iter()
                            .map(|(formal, star)| {
                                (
                                    at_name(formal),
                                    star.into_iter()
                                        .map(|annotation| into_annotation(annotation, &ids))
                                        .collect::<Vec<_>>()
                                        .into_boxed_slice(),
                                )
                            })
                            .collect::<NameMap<Box<[Annotation]>>>(),
                    )
                })
                .collect(),
            ctor_annotations: self
                .ctor_annotations
                .into_iter()
                .map(|(container, keys)| {
                    (
                        at_name(container),
                        keys.into_iter()
                            .map(|(key, star)| {
                                (
                                    at_name(key),
                                    star.into_iter()
                                        .map(|annotation| into_annotation(annotation, &ids))
                                        .collect::<Vec<_>>()
                                        .into_boxed_slice(),
                                )
                            })
                            .collect::<NameMap<Box<[Annotation]>>>(),
                    )
                })
                .collect(),
            library_annotations: self
                .library_annotations
                .into_iter()
                .map(|annotation| into_annotation(annotation, &ids))
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            type_args,
        }
    }
}

impl PersistedTopDecl {
    fn of(decl: &TopDecl, s: &mut Slice<'_>) -> Self {
        Self {
            kind: match decl.kind {
                MicroKind::Class => PersistedMicroKind::Class,
                MicroKind::Enum => PersistedMicroKind::Enum,
                MicroKind::Mixin => PersistedMicroKind::Mixin,
                MicroKind::Extension => PersistedMicroKind::Extension,
                MicroKind::TypeAlias => PersistedMicroKind::TypeAlias,
                MicroKind::Prefix => PersistedMicroKind::Prefix,
                MicroKind::TopLevelFn => PersistedMicroKind::TopLevelFn,
                MicroKind::TopLevelVar => PersistedMicroKind::TopLevelVar,
                MicroKind::TypeParam => PersistedMicroKind::TypeParam,
            },
            type_params: decl.type_params,
            type_param_names: decl
                .type_param_names
                .iter()
                .map(|&name| s.id(name))
                .collect(),
            var_ty: s.ty(&decl.var_ty),
            return_ty: s.ty(&decl.return_ty),
            formals: decl
                .formals
                .as_ref()
                .map(|formals| Box::new(s.formals(formals))),
            annotations: s.annotations(&decl.annotations),
        }
    }

    fn into_top_decl(self, ids: &[StringId], pool: &mut ArgPool) -> TopDecl {
        TopDecl {
            kind: match self.kind {
                PersistedMicroKind::Class => MicroKind::Class,
                PersistedMicroKind::Enum => MicroKind::Enum,
                PersistedMicroKind::Mixin => MicroKind::Mixin,
                PersistedMicroKind::Extension => MicroKind::Extension,
                PersistedMicroKind::TypeAlias => MicroKind::TypeAlias,
                PersistedMicroKind::Prefix => MicroKind::Prefix,
                PersistedMicroKind::TopLevelFn => MicroKind::TopLevelFn,
                PersistedMicroKind::TopLevelVar => MicroKind::TopLevelVar,
                PersistedMicroKind::TypeParam => MicroKind::TypeParam,
            },
            type_params: self.type_params,
            type_param_names: self
                .type_param_names
                .into_iter()
                .map(|at| ids[at as usize])
                .collect(),
            // The payload carries the spellings only: a restored model keeps
            // the unbounded face and the resolved bound ledger answers the
            // under-report direction for a top-level function's or alias's
            // own parameter (the same posture the payload's absent bound
            // columns keep for members).
            type_param_bounds: Box::new([]),
            var_ty: into_ty(self.var_ty, ids, pool),
            return_ty: into_ty(self.return_ty, ids, pool),
            formals: self
                .formals
                .map(|formals| Box::new(into_formals(*formals, ids, pool))),
            annotations: self
                .annotations
                .into_iter()
                .map(|annotation| into_annotation(annotation, ids))
                .collect(),
        }
    }
}

impl PersistedContainer {
    fn of(container: &Container, s: &mut Slice<'_>) -> Self {
        Self {
            kind: match container.kind {
                ContainerKind::Class => PersistedContainerKind::Class,
                ContainerKind::Enum => PersistedContainerKind::Enum,
                ContainerKind::Mixin => PersistedContainerKind::Mixin,
                ContainerKind::Extension => PersistedContainerKind::Extension,
                ContainerKind::ExtensionType => PersistedContainerKind::ExtensionType,
            },
            is_abstract: container.is_abstract,
            is_base: container.is_base,
            is_final: container.is_final,
            is_interface: container.is_interface,
            is_mixin_class: container.is_mixin_class,
            is_mixin_application: container.is_mixin_application,
            superclass: container.superclass.map(|name| s.id(name)),
            intro_superclass: container.intro_superclass,
            members: container
                .members
                .iter()
                .map(|(name, entry)| (s.id(*name), s.member(entry)))
                .collect(),
            type_params: container.type_params,
            type_param_names: s.ids(&container.type_param_names),
            type_param_bounds: container
                .type_param_bounds
                .iter()
                .map(|bound| s.ty(bound))
                .collect(),
            type_param_variances: container
                .type_param_variances
                .iter()
                .map(|variance| variance_code(*variance))
                .collect(),
            sealed: container.sealed,
            with_clause: s.ids(&container.with_clause),
            implements_clause: s.ids(&container.implements_clause),
            on_clause: s.ids(&container.on_clause),
            with_clause_args: s.args_column(&container.with_clause_args),
            implements_clause_args: s.args_column(&container.implements_clause_args),
            on_clause_args: s.args_column(&container.on_clause_args),
            superclass_args: s.args(container.superclass_args),
            header_residue: s.ids(&container.header_residue),
            primary_formals: container
                .primary_formals
                .iter()
                .map(|rep| PersistedRepFormal {
                    name: s.id(rep.formal.name),
                    ty: s.ty(&rep.formal.ty),
                    required: rep.formal.required,
                    name_offset: rep.name_range.offset,
                    name_length: rep.name_range.length,
                    covariant: rep.formal.covariant,
                    default_value: rep.formal.default_value.map(|text| s.id(text)),
                })
                .collect(),
            enum_constants: s.ids(&container.enum_constants),
            constructors: s.ids(&container.constructors),
            has_unnamed_constructor: container.has_unnamed_constructor,
            has_const_constructor: container.has_const_constructor,
            ctor_formals: container
                .ctor_formals
                .iter()
                .map(|(name, formals)| (s.id(*name), Box::new(s.formals(formals))))
                .collect(),
            factory_formals: container
                .factory_formals
                .iter()
                .map(|(name, formals)| (s.id(*name), Box::new(s.formals(formals))))
                .collect(),
            annotations: s.annotations(&container.annotations),
        }
    }

    fn into_container(self, ids: &[StringId], pool: &mut ArgPool) -> Container {
        Container {
            kind: match self.kind {
                PersistedContainerKind::Class => ContainerKind::Class,
                PersistedContainerKind::Enum => ContainerKind::Enum,
                PersistedContainerKind::Mixin => ContainerKind::Mixin,
                PersistedContainerKind::Extension => ContainerKind::Extension,
                PersistedContainerKind::ExtensionType => ContainerKind::ExtensionType,
            },
            is_abstract: self.is_abstract,
            is_base: self.is_base,
            is_final: self.is_final,
            is_interface: self.is_interface,
            is_mixin_class: self.is_mixin_class,
            is_mixin_application: self.is_mixin_application,
            superclass: self.superclass.map(|at| ids[at as usize]),
            intro_superclass: self.intro_superclass,
            members: self
                .members
                .into_iter()
                .map(|(at, entry)| (ids[at as usize], entry.into_member_entry(ids, pool)))
                .collect(),
            type_params: self.type_params,
            type_param_names: self
                .type_param_names
                .iter()
                .map(|&at| ids[at as usize])
                .collect(),
            type_param_bounds: self
                .type_param_bounds
                .into_iter()
                .map(|bound| into_ty(bound, ids, pool))
                .collect(),
            // The modifier column pads to its name column's length: a
            // pre-#3903 payload decodes with names but no modifiers, and
            // every in-memory consumer reads a well-formed parallel row
            // (the legacy code = no modifier written), never a short one.
            type_param_variances: {
                let mut variances: Vec<Option<Variance>> = self
                    .type_param_variances
                    .into_iter()
                    .map(variance_from_code)
                    .collect();
                variances.resize(self.type_param_names.len(), None);
                variances.into()
            },
            sealed: self.sealed,
            with_clause: self
                .with_clause
                .iter()
                .map(|&at| ids[at as usize])
                .collect(),
            implements_clause: self
                .implements_clause
                .iter()
                .map(|&at| ids[at as usize])
                .collect(),
            on_clause: self.on_clause.iter().map(|&at| ids[at as usize]).collect(),
            // The parallel columns pad to their name columns' length: a
            // pre-#3847 payload decodes with names but no arguments, and
            // every in-memory consumer reads a well-formed parallel row
            // (`EMPTY` = argument-less), never a short one.
            with_clause_args: {
                let mut args: Vec<ArgListId> = self
                    .with_clause_args
                    .into_iter()
                    .map(|list| into_args(list, ids, pool))
                    .collect();
                args.resize(self.with_clause.len(), ArgListId::EMPTY);
                args.into()
            },
            implements_clause_args: {
                let mut args: Vec<ArgListId> = self
                    .implements_clause_args
                    .into_iter()
                    .map(|list| into_args(list, ids, pool))
                    .collect();
                args.resize(self.implements_clause.len(), ArgListId::EMPTY);
                args.into()
            },
            on_clause_args: {
                let mut args: Vec<ArgListId> = self
                    .on_clause_args
                    .into_iter()
                    .map(|list| into_args(list, ids, pool))
                    .collect();
                args.resize(self.on_clause.len(), ArgListId::EMPTY);
                args.into()
            },
            superclass_args: into_args(self.superclass_args, ids, pool),
            header_residue: self
                .header_residue
                .iter()
                .map(|&at| ids[at as usize])
                .collect(),
            primary_formals: self
                .primary_formals
                .into_iter()
                .map(|rep| RepFormal {
                    formal: Formal {
                        name: ids[rep.name as usize],
                        ty: into_ty(rep.ty, ids, pool),
                        required: rep.required,
                        covariant: rep.covariant,
                        default_value: rep.default_value.map(|at| ids[at as usize]),
                    },
                    name_range: SourceRange {
                        offset: rep.name_offset,
                        length: rep.name_length,
                    },
                })
                .collect(),
            enum_constants: self
                .enum_constants
                .iter()
                .map(|&at| ids[at as usize])
                .collect(),
            constructors: self
                .constructors
                .iter()
                .map(|&at| ids[at as usize])
                .collect(),
            has_unnamed_constructor: self.has_unnamed_constructor,
            has_const_constructor: self.has_const_constructor,
            ctor_formals: self
                .ctor_formals
                .into_iter()
                .map(|(at, formals)| {
                    (
                        ids[at as usize],
                        Box::new(into_formals(*formals, ids, pool)),
                    )
                })
                .collect(),
            factory_formals: self
                .factory_formals
                .into_iter()
                .map(|(at, formals)| {
                    (
                        ids[at as usize],
                        Box::new(into_formals(*formals, ids, pool)),
                    )
                })
                .collect(),
            annotations: self
                .annotations
                .into_iter()
                .map(|annotation| into_annotation(annotation, ids))
                .collect(),
        }
    }
}

/// Restores one [`PersistedAnnotation`] to its model row (the decode side
/// shared by every annotation column — container, member, top-level,
/// extension face, and the side-map stars).
fn into_annotation(annotation: PersistedAnnotation, ids: &[StringId]) -> Annotation {
    Annotation {
        name: ids[annotation.name as usize],
        range: SourceRange {
            offset: annotation.offset,
            length: annotation.length,
        },
        args_text: annotation.args_text.map(|at| ids[at as usize]),
    }
}

impl PersistedMemberEntry {
    fn into_member_entry(self, ids: &[StringId], pool: &mut ArgPool) -> MemberEntry {
        MemberEntry {
            kind: match self.kind {
                PersistedMemberKind::Method => MemberKind::Method,
                PersistedMemberKind::Getter => MemberKind::Getter,
                PersistedMemberKind::Setter => MemberKind::Setter,
                PersistedMemberKind::Field => MemberKind::Field,
            },
            is_augment: self.is_augment,
            is_static: self.is_static,
            is_abstract: self.is_abstract,
            is_external: self.is_external,
            is_final: self.is_final,
            is_const: self.is_const,
            covariant: self.covariant,
            type_params: self.type_params,
            type_param_names: self
                .type_param_names
                .iter()
                .map(|&at| ids[at as usize])
                .collect(),
            type_param_bounds: self
                .type_param_bounds
                .into_iter()
                .map(|bound| into_ty(bound, ids, pool))
                .collect(),
            var_ty: into_ty(self.var_ty, ids, pool),
            return_ty: into_ty(self.return_ty, ids, pool),
            formals: self
                .formals
                .map(|formals| Box::new(into_formals(*formals, ids, pool))),
            annotations: self
                .annotations
                .into_iter()
                .map(|annotation| into_annotation(annotation, ids))
                .collect(),
            name_range: self
                .name_range
                .map_or(MemberEntry::MISSING_NAME_RANGE, |(offset, length)| {
                    SourceRange { offset, length }
                }),
        }
    }
}

/// One written-args payload row back to its interned slot (each argument
/// through [`into_ty`]; the empty list restores to `ArgListId::EMPTY`).
fn into_args(list: Vec<PersistedTy>, ids: &[StringId], pool: &mut ArgPool) -> ArgListId {
    let args: Vec<Ty> = list.into_iter().map(|ty| into_ty(ty, ids, pool)).collect();
    pool.intern(&args)
}

fn into_ty(ty: PersistedTy, ids: &[StringId], pool: &mut ArgPool) -> Ty {
    match ty {
        PersistedTy::Invalid => Ty::Invalid,
        PersistedTy::Unknown => Ty::Unknown,
        PersistedTy::Null => Ty::Null,
        PersistedTy::Dynamic => Ty::Dynamic,
        PersistedTy::Never => Ty::Never,
        PersistedTy::Void => Ty::Void,
        PersistedTy::Named {
            name,
            nullable,
            args,
        } => {
            let args: Vec<Ty> = args
                .into_iter()
                .map(|arg| into_ty(arg, ids, pool))
                .collect();
            pool.named(ids[name as usize], nullable, &args)
        }
        PersistedTy::Record {
            nullable,
            positional,
            named,
        } => {
            let positional: Vec<Ty> = positional
                .into_iter()
                .map(|ty| into_ty(ty, ids, pool))
                .collect();
            let named: Vec<(StringId, Ty)> = named
                .into_iter()
                .map(|(name, ty)| (ids[name as usize], into_ty(ty, ids, pool)))
                .collect();
            pool.record(&positional, &named, nullable)
        }
        PersistedTy::Function {
            nullable,
            type_params,
            type_params_named,
            return_ty,
            positional,
            named,
            required_positional,
        } => {
            let return_ty = into_ty(*return_ty, ids, pool);
            let positional: Vec<Ty> = positional
                .into_iter()
                .map(|ty| into_ty(ty, ids, pool))
                .collect();
            let named: Vec<(StringId, Ty)> = named
                .into_iter()
                .map(|(name, ty)| (ids[name as usize], into_ty(ty, ids, pool)))
                .collect();
            let names: Vec<(StringId, Option<Ty>)> = type_params_named
                .into_iter()
                .map(|(name, bound)| (ids[name as usize], bound.map(|b| into_ty(b, ids, pool))))
                .collect();
            // A pre-column payload decoded no split: every positional
            // formal reads required, the identity those binaries interned.
            let required_positional = required_positional
                .unwrap_or_else(|| u16::try_from(positional.len()).unwrap_or(u16::MAX));
            if names.is_empty() && type_params > 0 {
                // A pre-column payload: the count-only identity, exactly
                // as the writing binary interned it.
                pool.function_required(
                    type_params,
                    required_positional,
                    return_ty,
                    &positional,
                    &named,
                    nullable,
                )
            } else {
                pool.function_generic_required(
                    &names,
                    required_positional,
                    return_ty,
                    &positional,
                    &named,
                    nullable,
                )
            }
        }
    }
}

fn into_formals(formals: PersistedFormals, ids: &[StringId], pool: &mut ArgPool) -> Formals {
    let mut into = |formal: PersistedFormal| Formal {
        name: ids[formal.name as usize],
        ty: into_ty(formal.ty, ids, pool),
        required: formal.required,
        covariant: formal.covariant,
        default_value: formal.default_value.map(|at| ids[at as usize]),
    };
    Formals {
        positional: formals.positional.into_iter().map(&mut into).collect(),
        named: formals.named.into_iter().map(into).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MemberEntry;

    /// A representative model — every column populated — survives the
    /// payload round trip: the API signature (which hashes the whole face)
    /// is reproduced byte-exact, and the capture-time logs compare equal.
    #[test]
    #[expect(clippy::too_many_lines)] // long diagnostic-table dispatch
    fn model_round_trips_through_the_payload() {
        let strings = StringTable::new();
        let name = |text: &str| strings.intern(text);
        let range = SourceRange {
            offset: 7,
            length: 3,
        };
        let mut elements = FileElements::default();
        // Declared types with nested columns ride the round trip: the
        // member's return type is `List<int>` (a nested payload column),
        // the positional formal's type is `String Function(int)?` (the
        // function-shape columns), the named formal's `int` stays
        // argument-less (the reserved empty slot).
        let int = Ty::named(name("int"));
        let pool = elements.type_args_mut();
        let list_int = pool.named(name("List"), false, std::slice::from_ref(&int));
        let string = Ty::named(name("String"));
        let string_fn = pool.function(0, string, std::slice::from_ref(&int), &[], true);
        let member = move |text: &str| MemberEntry {
            kind: MemberKind::Method,
            is_augment: false,
            is_static: false,
            is_abstract: false,
            is_external: false,
            is_final: false,
            is_const: false,
            covariant: false,
            type_params: 1,
            type_param_names: Box::new([name(text)]),
            type_param_bounds: Box::default(),
            var_ty: Ty::Unknown,
            return_ty: list_int,
            formals: Some(Box::new(Formals {
                positional: Box::new([Formal {
                    name: name("x"),
                    ty: string_fn,
                    required: true,
                    covariant: true,
                    default_value: None,
                }]),
                named: Box::new([Formal {
                    name: name("y"),
                    ty: Ty::Unknown,
                    required: false,
                    covariant: false,
                    default_value: Some(name("3")),
                }]),
            })),
            annotations: Box::new([Annotation {
                name: name("override"),
                range,
                args_text: None,
            }]),
            name_range: range,
        };
        elements.decls = [(
            name("main"),
            TopDecl {
                kind: MicroKind::TopLevelFn,
                type_params: 0,
                type_param_names: Box::new([]),
                type_param_bounds: Box::new([]),
                var_ty: Ty::Unknown,
                return_ty: Ty::Void,
                formals: None,
                annotations: Box::new([]),
            },
        )]
        .into_iter()
        .collect();
        elements.containers = [(
            name("C"),
            Container {
                kind: ContainerKind::Class,
                is_abstract: true,
                is_base: true,
                is_final: false,
                is_interface: false,
                is_mixin_class: false,
                is_mixin_application: false,
                superclass: Some(name("Object")),
                intro_superclass: true,
                members: [name("m"), name("m=")]
                    .into_iter()
                    .map(|n| (n, member(strings.resolve(n))))
                    .collect(),
                type_params: 2,
                type_param_names: Box::new([name("K"), name("V")]),
                type_param_bounds: Box::new([Ty::Dynamic, Ty::named(name("Object"))]),
                // One written modifier and one modifier-less parameter:
                // both wire codes ride the round trip.
                type_param_variances: Box::new([Some(Variance::Invariant), None]),
                sealed: true,
                with_clause: Box::new([]),
                implements_clause: Box::new([name("I")]),
                on_clause: Box::new([]),
                with_clause_args: Box::new([]),
                implements_clause_args: Box::new([ArgListId::EMPTY]),
                on_clause_args: Box::new([]),
                superclass_args: ArgListId::EMPTY,
                header_residue: Box::new([name("R")]),
                primary_formals: Box::new([RepFormal {
                    formal: Formal {
                        name: name("rep"),
                        ty: Ty::named(name("int")),
                        required: true,
                        covariant: false,
                        default_value: None,
                    },
                    name_range: range,
                }]),
                enum_constants: Box::new([]),
                constructors: Box::new([name("named")]),
                has_unnamed_constructor: false,
                has_const_constructor: false,
                ctor_formals: [(
                    name("named"),
                    Box::new(Formals {
                        positional: Box::new([]),
                        named: Box::new([]),
                    }),
                )]
                .into_iter()
                .collect(),
                factory_formals: [].into_iter().collect(),
                annotations: Box::new([Annotation {
                    name: name("sealed"),
                    range: SourceRange {
                        offset: 0,
                        length: 7,
                    },
                    args_text: Some(name("('v')")),
                }]),
            },
        )]
        .into_iter()
        .collect();
        elements.container_order = Box::new([name("C")]);
        elements.decl_order = Box::new([name("main")]);
        elements.extension_faces = Box::new([ExtensionFace {
            name: Some(name("E")),
            on_type: Some(name("int")),
            on_type_nullable: false,
            on_ty: Ty::named(name("int")),
            type_param_names: Box::new([]),
            type_param_bounds: Box::new([]),
            members: [(name("e"), member("e"))].into_iter().collect(),
            annotations: Box::new([]),
        }]);
        elements.duplicates = Box::new([DuplicateDecl {
            name: name("d"),
            range,
            field_formal: true,
        }]);
        elements.arity_violations = Box::new([ArityDecl {
            violation: ArityViolation::Operator {
                name: name("=="),
                expected: 1,
                found: 2,
            },
            range,
        }]);
        // The anonymous-method capture rides the payload: an implicit entry
        // (no list) and an explicit one with a written parameter type.
        elements.anon_methods = Box::new([
            crate::model::AnonMethodInvocation {
                punctuation: range,
                null_aware: true,
                parens: None,
                param_count: 0,
                first_named: false,
                first_optional: false,
                param_ty: None,
                end: range.end(),
                is_expression: true,
                first_param: None,
            },
            crate::model::AnonMethodInvocation {
                punctuation: range,
                null_aware: false,
                parens: Some((range, range)),
                param_count: 1,
                first_named: false,
                first_optional: false,
                param_ty: Some((int, range)),
                end: range.end(),
                is_expression: true,
                first_param: Some(range),
            },
        ]);

        let payload = PersistedElements::of(&elements, &strings);
        let bytes = serde_json::to_vec(&payload).expect("serialize");
        let decoded: PersistedElements = serde_json::from_slice(&bytes).expect("deserialize");
        let restored = decoded.into_elements(&strings);

        assert_eq!(
            restored.api_signature(&strings),
            elements.api_signature(&strings),
            "the hashed element face survives the round trip"
        );
        assert_eq!(restored.decls, elements.decls);
        assert_eq!(restored.duplicates, elements.duplicates);
        assert_eq!(restored.arity_violations, elements.arity_violations);
        assert_eq!(restored.anon_methods, elements.anon_methods);
        assert_eq!(restored.container_order, elements.container_order);
        assert_eq!(restored.decl_order, elements.decl_order);
        // Members, the extension faces, and the representation formals are
        // inside the hashed face; the signature check above covers them.
        // Spot-check one map for shape.
        let restored_c = restored.container(name("C")).expect("container C");
        assert_eq!(restored_c.members.len(), 2);
        assert!(restored_c.members.contains_key(&name("m=")));
        assert_eq!(restored_c.annotations[0].name, name("sealed"));
        let restored_face = &restored.extension_faces[0];
        assert_eq!(restored_face.name, Some(name("E")));
        assert_eq!(restored_face.on_type, Some(name("int")));
        assert_eq!(restored_c.primary_formals[0].formal.name, name("rep"));
        // The argument column round trips as content and re-interns onto a
        // canonical slot: equal id, equal display (`List<int>`).
        let restored_member = &restored_c.members[&name("m")];
        assert_eq!(restored_member.return_ty, list_int);
        assert_eq!(
            restored_member
                .return_ty
                .render(&strings, restored.type_args()),
            "List<int>"
        );
        // The function-shape columns ride the same way: equal id, equal
        // display (`String Function(int)?`).
        let restored_formals = restored_member.formals.as_deref().expect("formals");
        assert_eq!(restored_formals.positional[0].ty, string_fn);
        assert_eq!(
            restored_formals.positional[0]
                .ty
                .render(&strings, restored.type_args()),
            "String Function(int)?"
        );
        // The #1637 capture columns ride the payload: the member's star,
        // the formals' covariant bits, and the default-value texts.
        assert_eq!(restored_member.annotations.len(), 1);
        assert_eq!(restored_member.annotations[0].name, name("override"));
        assert_eq!(restored_member.annotations[0].args_text, None);
        assert!(restored_formals.positional[0].covariant);
        assert_eq!(restored_formals.positional[0].default_value, None);
        assert!(!restored_formals.named[0].covariant);
        assert_eq!(restored_formals.named[0].default_value, Some(name("3")));
        // The name-token anchor rides too: the round trip preserves it
        // exactly (the context-row faces resolve through it).
        assert_eq!(restored_member.name_range, range);
    }

    /// The restore path normalizes the payload's name rows to the map's
    /// sorted invariant (#1778): a payload whose rows arrive in arbitrary
    /// order (a foreign-produced or hand-edited payload) decodes to the
    /// identical model — row order, hashed face, and map equality — so the
    /// restored side never carries the payload's accident of order.
    #[test]
    fn restore_normalizes_shuffled_name_rows() {
        let strings = StringTable::new();
        let name = |text: &str| strings.intern(text);
        let member = || MemberEntry {
            kind: MemberKind::Method,
            is_augment: false,
            is_static: false,
            is_abstract: false,
            is_external: false,
            is_final: false,
            is_const: false,
            covariant: false,
            type_params: 0,
            type_param_names: Box::new([]),
            type_param_bounds: Box::default(),
            var_ty: Ty::Unknown,
            return_ty: Ty::Void,
            formals: Some(Box::new(Formals {
                positional: Box::new([]),
                named: Box::new([]),
            })),
            annotations: Box::default(),
            name_range: MemberEntry::MISSING_NAME_RANGE,
        };
        let mut elements = FileElements::default();
        elements.decls = [
            (name("zeta"), TopDecl::bare(MicroKind::TopLevelFn)),
            (name("alpha"), TopDecl::bare(MicroKind::TopLevelVar)),
        ]
        .into_iter()
        .collect();
        elements.containers = [(
            name("C"),
            Container {
                kind: ContainerKind::Class,
                is_abstract: false,
                is_base: false,
                is_final: false,
                is_interface: false,
                is_mixin_class: false,
                is_mixin_application: false,
                superclass: None,
                intro_superclass: false,
                members: [(name("b"), member()), (name("a"), member())]
                    .into_iter()
                    .collect(),
                type_params: 0,
                type_param_names: Box::new([]),
                type_param_bounds: Box::new([]),
                type_param_variances: Box::new([]),
                sealed: false,
                with_clause: Box::new([]),
                implements_clause: Box::new([]),
                on_clause: Box::new([]),
                with_clause_args: Box::new([]),
                implements_clause_args: Box::new([]),
                on_clause_args: Box::new([]),
                superclass_args: ArgListId::EMPTY,
                header_residue: Box::new([]),
                primary_formals: Box::new([]),
                enum_constants: Box::new([]),
                constructors: Box::new([]),
                has_unnamed_constructor: true,
                has_const_constructor: false,
                ctor_formals: [(
                    name("C"),
                    Box::new(Formals {
                        positional: Box::new([]),
                        named: Box::new([]),
                    }),
                )]
                .into_iter()
                .collect(),
                factory_formals: [].into_iter().collect(),
                annotations: Box::new([]),
            },
        )]
        .into_iter()
        .collect();
        elements.container_order = Box::new([name("C")]);

        // The payload's name rows deliberately leave in the opposite of the
        // map's order: restore must normalize, not preserve.
        let mut payload = PersistedElements::of(&elements, &strings);
        payload.decls.reverse();
        payload.containers[0].1.members.reverse();
        payload.containers[0].1.ctor_formals.reverse();
        let bytes = serde_json::to_vec(&payload).expect("serialize");
        let decoded: PersistedElements = serde_json::from_slice(&bytes).expect("deserialize");
        let restored = decoded.into_elements(&strings);

        assert_eq!(restored.decls, elements.decls, "decl rows normalize sorted");
        let restored_c = restored.container(name("C")).expect("container C");
        let member_ids: Vec<StringId> = restored_c.members.iter().map(|(key, _)| *key).collect();
        let mut sorted = member_ids.clone();
        sorted.sort_unstable();
        assert_eq!(member_ids, sorted, "member rows iterate ascending by id");
        assert_eq!(
            restored.api_signature(&strings),
            elements.api_signature(&strings),
            "the hashed element face is payload-order free"
        );
    }
}
