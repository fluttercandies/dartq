//! The collecting listener: drives the parser's [`ParserListener`] event
//! stream into a [`FileElements`] model (the `src/tests/collector.rs`
//! collecting-listener precedent, applied to the declaration surface).
//!
//! # Capture mechanics
//!
//! The parser takes its listener by value and hands back nothing, so
//! [`collect`] keeps the collector in its own scope and lends it to the
//! parse through the multiplexer: the builder is a plain owned field, every
//! event pays no share-count or borrow-flag check at all. Capture keys off
//! declaration-carrying events only — expression
//! and reference identifier contexts are ignored, so bodies contribute
//! nothing:
//!
//! * Container opens (`begin_class_declaration`,
//!   `begin_named_mixin_application`, `begin_mixin_declaration`,
//!   `begin_enum_declaration`, `begin_extension_declaration`,
//!   `begin_extension_type_declaration`) push an open container and seed its
//!   top-level name; the matching end pops it. Unnamed extensions keep
//!   capturing (no top-level name); their members surface only in their
//!   [`ExtensionFace`].
//! * Superclass edges: `handle_class_extends(Some(_))` and
//!   `begin_named_mixin_application` arm a one-shot capture; the armed
//!   `TypeReference`/`TypeReferenceContinuation` identifier names the
//!   superclass (a qualified `p.S` keeps `S`, the continuation), committed
//!   at `handle_qualified`/`handle_type` — the first type after `extends`
//!   or the head type of a named mixin application. `with`/`implements`/`on`
//!   faces capture through their clause events, each event claiming only the
//!   names written inside its clause; unclaimed names (`extends A, B`
//!   overflow per `ast_builder.dart:3972-3982`, recovery residue) land in
//!   [`Container::header_residue`] and are never consulted as super-faces.
//!   Extensions latch their `on` type the same way (the [`ExtensionFace`]
//!   applicability anchor), and extension types capture their
//!   primary-constructor formals as the representation-field facts.
//! * Field groups (`begin_fields` … `end_fields`/`end_top_level_fields`)
//!   carry their `static` bit at open; each `FieldDeclaration`/
//!   `TopLevelVariableDeclaration` identifier commits immediately under
//!   that bit, with the group's declared [`Ty`] latched at the first name
//!   (one `parse_type` per group). Enum constants (`EnumValueDeclaration`)
//!   commit as static fields of the enum.
//! * Executables: `begin_method` carries name/static/get-or-set directly;
//!   a top-level method's name arrives via the
//!   `TopLevelFunctionDeclaration` identifier event and its get-or-set only
//!   at `end_top_level_method`. The formal table (positional + named, with
//!   declared types) is collected while `end_formal_parameter` reports at
//!   formal-nesting depth 1 and attached to the executable once (the
//!   attach-once guard keeps closures in bodies or default values from
//!   clobbering it). Return types latch at the name identifier event —
//!   `begin_method`/`begin_top_level_method` fire before the return type's
//!   `parse_type`, the name fires after it.
//! * Typedef names arrive via the `TypedefDeclaration` identifier event
//!   between `begin_typedef`/`end_typedef`.
//! * `begin_type_variable` names land in the unit's name set tagged
//!   `typeParam`; the depth-1 group's count latches onto the pending
//!   declaration (method, top-level function, typedef, or innermost open
//!   container). The `executable_header_done` flag keeps body declarations
//!   (local functions, closures) from clobbering a header count.
//! * Declared types arm at `handle_type`/`handle_void_keyword` and disarm
//!   at `handle_no_type` — every declaration head (typed or not) runs one
//!   `parse_type`, so the arm never leaks across declarations. The
//!   written-type capture (#728) rides the same discipline: an annotation
//!   site's argument group feeds a `TreeSink`, the completing head
//!   finalizes a single-root tree beside the armed type, and the
//!   consuming declaration (`take_armed`) interns it bottom-up through
//!   [`FileElements::type_args_mut`] — the pool's only intern entry, so
//!   the pools stay capture-immutable after `collect`. Poisoned shapes
//!   (function/record types inside the tree) and group-less heads stay
//!   argument-less.
//! * Declaration-arity violations (operator parameter counts, setter
//!   parameter shape) are logged at commit into
//!   [`FileElements::arity_violations`]; hash-map order must not reach the
//!   report.
//!
//! Recovery-synthetic identifiers (parser-inserted token ids past the token
//! table) carry no honest text; their names are skipped. Setter names are
//! rewritten to `name=` at capture (one interning per setter — capture-time
//! cost, not lookup-time).

#![allow(clippy::semicolon_if_nothing_returned)]
use crate::capture::{TreeSink, TypeTree};
use crate::model::{
    Annotation, AnonMethodInvocation, ArgListId, ArgPool, ArityDecl, ArityViolation, AugKind,
    AugTarget, AugmentDecl, AugmentFormal, AugmentModifiers, AugmentTypeParam, ConstCreationFace,
    Container, ContainerKind, DuplicateDecl, Entry, ExtensionFace, FileElements, Formal, Formals,
    MemberEntry, MemberKind, MicroKind, NameMap, NameMapBuilder, RepFormal, TopDecl, Ty,
};
use dartq_parser::{
    ConstructorReferenceContext, DeclarationKind, FormalParameterKind, IdentifierContext, Parser,
    ParserFeatures, ParserListener, TokenId,
};
use dartq_parser::{MemberKind as ParserMemberKind, TokenSpan as Token};
use dartq_resolution::{ClassModifiers, DeclKind};
use dartq_scanner::{Keyword, TokenKind, TokenTable};
use dartq_source::{StringId, StringTable};
use dartq_types::Variance;
use rustc_hash::FxHashMap;

use dartq_source::SourceRange;

/// The binary/unary operator spellings with a fixed expected parameter count
/// (`error_verifier.dart:5688-5727`): `[]=` wants 2, these want 1, `~`
/// wants 0, and `-` allows 0 or 1 (minus template).
const OPERATORS_WITH_ONE_PARAMETER: [&str; 16] = [
    "<", ">", "<=", ">=", "==", "+", "/", "~/", "*", "%", "|", "^", "&", "<<", ">>", ">>>",
];

/// The open prefixed-annotation latch depth bound
/// (`Builder::pending_qualified`): a prefix whose completion never fires
/// (a recovery shape) leaves its entry behind until an enclosing head's
/// completion truncates past it; past this depth the oldest entry drops,
/// so the stack never grows without bound. Real annotations nest a
/// handful of prefixed heads at most.
const MAX_OPEN_QUALIFIED: usize = 32;

/// One member-claim bit of a container's duplicate scope: the oracle's
/// `_checkDuplicateIdentifier` keys every member by its BARE lexeme
/// (a setter `foo` claims `foo`, not `foo=`) and merges a lone getter
/// with a lone setter into a getter/setter pair — every other
/// combination collides (member_duplicate_definition_verifier.dart:297-346).
pub(crate) const DUP_GETTER: u8 = 1;
pub(crate) const DUP_SETTER: u8 = 2;
pub(crate) const DUP_OTHER: u8 = 4;
pub(crate) const DUP_PAIR: u8 = DUP_GETTER | DUP_SETTER;

/// The `decls` name-claim precedence of one top-level declaration kind —
/// the addition order of the oracle's `LibraryDeclarations` constructor
/// (upstream Dart SDK source, pkg/analyzer
/// lib/src/dart/element/scope.dart:317-326): every getter (real ones and
/// every variable's induced getter, scope's `library.getters`) claims the
/// getter map first, then enums, extensions, extension types, top-level
/// functions, type aliases, mixins, and finally classes; setters feed a
/// separate map. `_getters[id] ??=` keeps the FIRST add (scope.dart:880-885),
/// so a name colliding across kinds resolves to the earliest tier —
/// never to the first declaration in source order. A lower number claims
/// the `decls` slot; equal tiers keep the sitting declaration (one
/// upstream kind list is element-ordered, matching the unit's source
/// order). The duplicate report is independent of the winner: the second
/// declaration in SOURCE order always reports, as upstream's `checkUnit`
/// first-wins-per-unit scope does
/// (duplicate_definition_verifier.dart:116-342).
const TIER_ACCESSOR: u8 = 0;
/// See [`TIER_ACCESSOR`].
const TIER_ENUM: u8 = 1;
/// See [`TIER_ACCESSOR`].
const TIER_EXTENSION: u8 = 2;
/// See [`TIER_ACCESSOR`].
const TIER_EXTENSION_TYPE: u8 = 3;
/// See [`TIER_ACCESSOR`].
const TIER_FUNCTION: u8 = 4;
/// See [`TIER_ACCESSOR`].
const TIER_TYPE_ALIAS: u8 = 5;
/// See [`TIER_ACCESSOR`].
const TIER_MIXIN: u8 = 6;
/// See [`TIER_ACCESSOR`].
const TIER_CLASS: u8 = 7;

/// An open container on the capture stack.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is one declared modifier keyword or one capture bit"
)]
struct OpenContainer {
    /// Lookup spelling with the name token's span (the duplicate log's
    /// location surface; the spelling is what the model keeps).
    name: Option<(StringId, SourceRange)>,
    kind: ContainerKind,
    superclass: Option<StringId>,
    /// The header's `abstract` modifier (class-family only).
    is_abstract: bool,
    /// The header's `base`/`final`/`interface` keywords and the `mixin
    /// class` form (the class-modifier fact set; the resolution graph's
    /// `declare_class` feed and the modifier restriction checks read them).
    is_base: bool,
    is_final: bool,
    is_interface: bool,
    is_mixin_class: bool,
    /// The named mixin application form (`class X = S with M` or
    /// `mixin class X = S with M`) — the `= ` alias form, not a body
    /// declaration. [`Container::is_mixin_application`] carries it.
    is_mixin_application: bool,
    /// The member name set so far (sorted-insert; sealed into the
    /// finished [`Container::members`] at the close).
    members: NameMapBuilder<MemberEntry>,
    /// The index of this container's member-claim scope row in
    /// [`Builder::member_scopes`] (bare lexeme → `DUP_*` bits), mirroring
    /// the oracle's per-element `instanceScope`/`staticScope` —
    /// getter/setter pair merges and every other same-name claim report
    /// there, independently of the keep-first `members` map. The row lives
    /// on the ELEMENT, not the declaration: an `augment` container opens
    /// with its introduction's index, so a merged element's members share
    /// one scope.
    scope: usize,
    type_params: u16,
    /// The header's type-parameter spellings in declaration order (the
    /// container-open take of the buffered group; empty when the header
    /// parsed none — the `header_type_params` count keys the take).
    type_param_names: Vec<StringId>,
    /// The header's type-variable bounds, parallel to `type_param_names`
    /// (`Dynamic` for an absent bound).
    type_param_bounds: Vec<Ty>,
    /// The header's written variance modifiers, parallel to
    /// `type_param_names` (`None` = no modifier — the legacy default): the
    /// class / enum / mixin header window is the only one the parser opens
    /// with `allowsVariance: true`, so every other kind opens with an empty
    /// column.
    type_param_variances: Vec<Option<Variance>>,
    /// The `sealed` modifier was present on the class header.
    sealed: bool,
    /// The header's clause type names, per clause family and in written
    /// order (the `with`/`implements`/`on` split).
    with_clause: Vec<StringId>,
    implements_clause: Vec<StringId>,
    on_clause: Vec<StringId>,
    /// The clause faces' written type arguments, parallel to the name
    /// columns above (`with M<V>` keeps the interned `[V]` list; an
    /// argument-less or dropped face carries `ArgListId::EMPTY`). Sealed
    /// with the names at the close; the augment fold merges them with the
    /// same keep-first rule the names get.
    with_clause_args: Vec<ArgListId>,
    implements_clause_args: Vec<ArgListId>,
    on_clause_args: Vec<ArgListId>,
    /// The superclass head's written type arguments (`extends S<int>` / a
    /// named mixin application's head type); `ArgListId::EMPTY` when the
    /// head wrote none. The augment fold fills it only when it fills the
    /// superclass edge itself.
    superclass_args: ArgListId,
    /// Unattributed header-window names (extends overflow, recovery
    /// residue); never a super-face.
    header_residue: Vec<StringId>,
    /// Extension-type primary-constructor formals (the representation-field
    /// family's facts); empty for every other kind.
    primary_formals: Vec<RepFormal>,
    /// The enum's constants in declaration order.
    enum_constants: Vec<StringId>,
    /// The named constructor selectors declared so far, and whether a
    /// declared constructor is unnamed (the implicit default joins at the
    /// container's close, where an empty `ctor_named` without the flag
    /// means no constructor was declared at all). `ctor_declared` counts
    /// declarations so a mismatched-name factory (`factory H` in
    /// `class G` — a named constructor registering no selector here)
    /// still kills the implicit default.
    ctor_named: Vec<StringId>,
    ctor_has_unnamed: bool,
    ctor_declared: u32,
    /// A declared constructor or factory carried `const`.
    ctor_const: bool,
    /// The constructors' formal-parameter tables by lookup spelling (the
    /// selector for `A.named`, the container's name for `A()`); flushed
    /// into the finished [`Container::ctor_formals`].
    ctor_formals: NameMapBuilder<Box<Formals>>,
    factory_formals: NameMapBuilder<Box<Formals>>,
    /// The declaration's metadata star (`crate::model::Annotation`),
    /// drained from the builder's pending buffer at the open.
    annotations: Vec<Annotation>,
    /// The header's `augment` keyword (the container is an augmentation
    /// declaration) with its span.
    augment_kw: Option<SourceRange>,
    /// The header's own modifier keyword spans (the modifier-extra rows
    /// anchor at them).
    augment_modifiers: AugmentModifiers,
    /// The header's type parameters as written (names, bounds, spans) —
    /// zipped at the open from the buffered header group when the container
    /// is an augmentation.
    augment_type_params: Vec<AugmentTypeParam>,
    /// The header's `extends` keyword span, latched at
    /// `handle_class_extends` while the container is an augmentation.
    augment_extends: Option<SourceRange>,
}

/// One declared container's member-claim scope, alive for the whole unit:
/// the oracle's per-ELEMENT `_InstanceElementContext`. Upstream resolves the
/// context through `_getElementContext(fragment.element.firstFragment)`
/// (upstream Dart SDK source,
/// `pkg/analyzer/lib/src/error/member_duplicate_definition_verifier.dart`
/// `_checkClassMembers`), so every fragment of one merged element — the
/// introduction and each of its augmentations — shares ONE
/// `instanceScope`/`staticScope` pair. Each row is one declaration's pair;
/// an `augment` declaration opens with its introduction's row instead of a
/// fresh one.
struct MemberScope {
    /// The container's own name; [`StringId::NONE`] for an unnamed
    /// extension, whose scope never matches an augmentation.
    name: StringId,
    /// The instance-member claims (the oracle's `instanceScope`).
    instance: NameMapBuilder<u8>,
    /// The static-member claims (the oracle's `staticScope`).
    statics: NameMapBuilder<u8>,
}

/// One element's constructor declarations across the fragments collected so
/// far: the count (the implicit default's gate) and whether an explicit
/// unnamed constructor is among them. Copied off the open container at every
/// fragment's close and summed per element by [`Builder::fold_fragment`] —
/// the finished [`Container`] cannot answer either question once collapsed
/// into `has_unnamed_constructor` (an explicit `C()` and an implicit default
/// both read `true` with an empty selector list, yet only the first survives
/// an augmentation's named constructor).
#[derive(Clone, Copy, Default)]
struct CtorFacts {
    /// Declarations seen, mismatched-name factories included
    /// (`OpenContainer::ctor_declared`).
    declared: u32,
    /// An EXPLICIT unnamed constructor is among them
    /// (`OpenContainer::ctor_has_unnamed`).
    explicit_unnamed: bool,
}

/// The open constructor's capture: the named selectors it declares plus
/// its unnamed flag (`A()` keeps the flag; `A.named()` records the selector
/// and clears it).
struct CtorCapture {
    named: Vec<StringId>,
    has_unnamed: bool,
    /// The constructor's completeness source (upstream
    /// `ConstructorFragmentImpl.isComplete` = `nonEmptyBody ||
    /// initializers.isNotEmpty || initializing formals || redirect ||
    /// external`): an initializer list, a body, an initializing formal, or
    /// a redirect latches it. Feeds the constructor's [`AugTarget`] row —
    /// the `declaration_already_complete` chain walk.
    completion: bool,
}

/// One open anonymous-method invocation (the anonymous-methods experiment's
/// member): the raw facts the [`AnonMethodInvocation`] row seals from at the
/// end event. The shape/type verdicts re-derive in the diagnose pass — the
/// capture stays a dumb recorder.
struct PendingAnonMethod {
    /// The `.`/`?.`/`..`/`?..` punctuation's span.
    punctuation: SourceRange,
    /// The punctuation was null-aware (its source lexeme starts with `?`).
    null_aware: bool,
    /// The written parameter list's `(` span, latched at
    /// `begin_formal_parameters` and completed with the `)` at
    /// `end_formal_parameters`; `None` = the implicit form.
    parens: Option<(SourceRange, Option<SourceRange>)>,
    /// The collector's `formal_depth` INSIDE the captured list (the
    /// post-increment value at its `begin_formal_parameters`) — the guard
    /// that keeps nested function-type formal lists out of the count.
    list_depth: u32,
    /// The declared parameter count (`end_formal_parameters`).
    param_count: u16,
    /// The first formal's shape bits, latched at its `end_formal_parameter`.
    first_named: bool,
    first_optional: bool,
    /// The first formal's written type and the annotation's span, read off
    /// the armed type before the existing capture consumes it.
    param_ty: Option<(Ty, SourceRange)>,
    /// The first formal was seen (`end_formal_parameter` ran at
    /// [`PendingAnonMethod::list_depth`]).
    param_seen: bool,
    /// A function-typed suffix opened on the first formal
    /// (`begin_function_typed_formal_parameter` at the list depth): the
    /// written `int` of `int g(String)` is the return type, not the
    /// parameter's type — upstream skips the type check for those.
    param_fn_typed: bool,
    /// The first formal's name token span (latched with the shape bits);
    /// the seal gates it on the surviving-list conditions.
    param_name: Option<SourceRange>,
}

/// The clause family a buffered header-window name belongs to; the parser's
/// clause-boundary events (`handle_class_with_clause` /
/// `handle_enum_with_clause` / `handle_mixin_on` / `handle_implements`)
/// decide it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum HeaderClause {
    With,
    Implements,
    On,
}

/// The attribution a clause boundary event applies to the buffered window:
/// the names the event claims join the clause list, the rest are residue
/// (`Container::header_residue`) — never consulted as super-faces.
#[derive(Clone, Copy)]
enum ClauseClaim {
    /// The clause keyword's offset (`handle_*_with_clause`): names written
    /// after the keyword belong to the clause, names before it are the
    /// `extends` overflow the oracle discards
    /// (`ast_builder.dart:3972-3982`).
    Keyword(u32),
    /// The clause's own type count (`handle_implements` / `handle_mixin_on`
    /// carry it): the trailing `count` names belong to the clause, anything
    /// earlier is residue. A zero count claims nothing
    /// (`handle_implements(None, 0)`).
    Trailing(usize),
}

/// A class member executable between `begin_method` and `end_method`.
struct PendingMember {
    /// Lookup spelling, kind, and the name token's span; `None` when the name
    /// is unrecoverable.
    shape: Option<(StringId, MemberKind, SourceRange)>,
    is_static: bool,
    /// The `external` modifier was present.
    is_external: bool,
    /// A function body opened (`{ ... }` or `=> ...`) — its absence with a
    /// non-external member is the abstract shape.
    has_body: bool,
    type_params: u16,
    /// The member's own type-parameter names, in declaration order.
    type_param_names: Vec<StringId>,
    /// Their declared bounds, parallel to `type_param_names`.
    type_param_bounds: Vec<Ty>,
    return_ty: Ty,
    formals: Option<Box<Formals>>,
    /// The member's own metadata star, claimed at `begin_method` (the star
    /// precedes the begin) so body-local metadata never joins it.
    annotations: Vec<Annotation>,
}

/// A top-level executable between `begin_top_level_method` and its end; the
/// name arrives from the identifier event, get-or-set from the end event.
struct PendingTop {
    name: Option<(StringId, SourceRange)>,
    type_params: u16,
    type_param_names: Vec<StringId>,
    /// Their declared bounds, parallel to `type_param_names` and taken with
    /// them at the depth-1 close (`Dynamic` for an absent bound) — the
    /// resolved bound ledger's per-spelling face.
    type_param_bounds: Vec<Ty>,
    return_ty: Ty,
    formals: Option<Box<Formals>>,
    is_external: bool,
    has_body: bool,
    /// The declaration's own metadata star, claimed at
    /// `begin_top_level_method` (the star precedes the begin) so body-local
    /// metadata never joins it.
    annotations: Vec<Annotation>,
}

/// One conservatively parsed type spelling of a typed collection
/// literal's argument list ([`Builder::typed_literal_initializer_ty`]):
/// a dot-joined identifier head, its own written arguments, and a
/// trailing `?` — interned into a `Ty` after the whole group parses.
struct LiteralTypeSpelling {
    head: String,
    nullable: bool,
    args: Vec<LiteralTypeSpelling>,
}

/// A typedef between `begin_typedef` and `end_typedef`.
struct PendingTypedef {
    name: Option<(StringId, SourceRange)>,
    type_params: u16,
    /// The declaration's own type-parameter spellings, in declaration
    /// order (taken from [`Builder::type_var_group`] when the depth-1
    /// group closes) — the use-site substitution face zips the written
    /// arguments against it.
    type_param_names: Vec<StringId>,
    /// The declaration's own type-parameter bounds, parallel to
    /// [`PendingTypedef::type_param_names`] (`Dynamic` for an absent
    /// bound) — taken at the same first depth-1 close.
    type_param_bounds: Vec<Ty>,
    /// The old-style head's return type, latched at the name identifier
    /// (`typedef int fx(int)` — `int` parses between `typedef` and the
    /// name). The modern `=` arm never reads it (its RHS arms later).
    return_ty: Ty,
    /// The old-style alias's formal list (depth-0 `FunctionTypeAlias`
    /// group, [`Builder::attach_formals`]' typedef arm) — the columns of
    /// the synthesized function type `end_typedef` interns.
    formals: Option<Box<Formals>>,
    /// The declaration's metadata star, claimed at `begin_typedef` (the
    /// star precedes the begin — the same claim `begin_top_level_method`
    /// makes for the function face).
    annotations: Vec<Annotation>,
}

/// An `augment` executable under construction (`begin_method` /
/// `begin_top_level_method` / `begin_constructor` / `begin_factory` through
/// its end event): the staged [`AugmentDecl`] facts, fields filled by the
/// events between the pair.
struct PendingAug {
    kind: AugKind,
    name: StringId,
    display_name: StringId,
    name_range: SourceRange,
    augment_kw: SourceRange,
    container: Option<StringId>,
    is_static: bool,
    type_params: Vec<AugmentTypeParam>,
    type_params_close: Option<SourceRange>,
    return_ty: Option<Ty>,
    return_ty_range: Option<SourceRange>,
    formals: Vec<AugmentFormal>,
    parens: Option<(SourceRange, SourceRange)>,
    group_open: Option<SourceRange>,
    const_kw: Option<SourceRange>,
    factory_kw: Option<SourceRange>,
    /// A function body opened (`{ ... }` or `=> ...`): the
    /// `declaration_already_complete` completeness bit (`isComplete` =
    /// `external || nonEmptyBody` for executables; the constructor face adds
    /// initializers/redirects/initializing formals).
    has_body: bool,
    /// The `external` modifier was present.
    is_external: bool,
    /// Initializer list, redirecting factory body, or initializing
    /// formal/super formal — the constructor-only completeness sources.
    ctor_completion: bool,
}

/// An enclosing type-variable group's five pending buffers, parked while a
/// nested `<>` inside one of its bounds parses its own quantifier (#3748).
struct TypeVarFrame {
    group: Vec<StringId>,
    bounds: Vec<Ty>,
    ranges: Vec<SourceRange>,
    bound_ranges: Vec<Option<SourceRange>>,
    variances: Vec<Option<Variance>>,
}

/// The capture state shared between the listener and [`collect`].
#[expect(clippy::struct_excessive_bools)] // latch flags mirror the parser's event stream
struct Builder<'src, 'tab> {
    source: &'src str,
    tokens: &'tab TokenTable,
    strings: &'src StringTable,
    /// The unit's canonical argument pool (the only intern entry — see
    /// [`FileElements::type_args_mut`]); moves into the finished model.
    type_args: ArgPool,
    /// Top-level declarations captured so far; sealed into the model's
    /// `FileElements::decls` at [`Builder::finish`].
    decls: NameMapBuilder<TopDecl>,
    /// Top-level const variables whose initializer is one bare const
    /// creation; sealed into `FileElements::const_creations` at
    /// [`Builder::finish`] (the cross-library instance-equality face).
    const_creations: NameMapBuilder<ConstCreationFace>,
    /// A top-level `const` field group is open (the face capture's gate —
    /// member and local groups never latch it).
    top_const_group: bool,
    /// Named containers closed so far; sealed into the model's
    /// `FileElements::containers` at [`Builder::finish`] (the open
    /// containers live on [`Builder::containers`]). One row per ELEMENT and
    /// unit: an `augment` fragment folds into the row its element already
    /// claimed here ([`Builder::fold_fragment`]).
    named_containers: NameMapBuilder<Container>,
    /// Each claimed row's constructor declarations across its fragments.
    /// The finished [`Container`] keeps only the DERIVED
    /// `has_unnamed_constructor`, while a fragment folding into the element
    /// must add its own declarations to the element's count before that flag
    /// is re-derived: the implicit default exists only when NO fragment
    /// declares a constructor (`class C {} augment class C {C.named();}`
    /// leaves `C()` undefined). Upstream builds the merged element's
    /// constructor list from every fragment and synthesizes the default off
    /// that list (upstream Dart SDK source,
    /// `pkg/analyzer/lib/src/dart/element/element.dart`
    /// `ClassElementImpl.constructors`). Every row insert writes the entry,
    /// so a fold always finds its element's facts.
    element_ctors: FxHashMap<StringId, CtorFacts>,
    containers: Vec<OpenContainer>,
    /// Every declared container's member-claim scope, in declaration order
    /// (the open container indexes it through [`OpenContainer::scope`]).
    /// The rows outlive their declarations because the oracle's scopes hang
    /// off the merged ELEMENT, not the fragment: an `augment` claims into
    /// the introduction's pair (upstream
    /// `member_duplicate_definition_verifier.dart` `_checkClassMembers`
    /// resolves `_getElementContext(fragment.element.firstFragment)`).
    member_scopes: Vec<MemberScope>,
    /// The top-level setter claims (`definedSetters`, upstream
    /// `duplicate_definition_verifier.dart` checkUnit): a non-final
    /// top-level variable claims its induced `name=` setter alongside
    /// its getter, so a later `set name` or a same-name setter claim
    /// collides here; `decls` keys the induced setter under `name=`
    /// only when a real setter declares it.
    top_setters: NameMapBuilder<()>,
    /// Declaration-order container names and the unit's extension faces;
    /// sealed into boxed slices at [`Builder::finish`].
    container_order: Vec<StringId>,
    /// Each `decls` name in the order of its first declaration
    /// ([`FileElements::declaration_order`]).
    decl_order: Vec<StringId>,
    extension_faces: Vec<ExtensionFace>,
    /// Capture-time duplicate/arity logs; sealed into boxed slices at
    /// [`Builder::finish`].
    duplicates: Vec<DuplicateDecl>,
    /// Wildcard-`_` second declarations (same shape as `duplicates`, a
    /// separate log — upstream `_` declarations never collide under the
    /// wildcards feature, so these rows emit conditionally at diagnose
    /// time rather than unconditionally from `duplicates`).
    wildcard_dups: Vec<DuplicateDecl>,
    arity_violations: Vec<ArityDecl>,
    /// The anonymous-method invocations, sealed into the model's
    /// `anon_methods` at [`Builder::finish`] (the
    /// `anonymous_method_wrong_parameter_*` capture face).
    anon_methods: Vec<AnonMethodInvocation>,
    /// The open anonymous-method invocations (the experiment's members nest
    /// — `1.() { 2.(a) {}; }`); popped at their end events.
    pending_anon: Vec<PendingAnonMethod>,
    /// Finished `augment` declarations (the augmentation verifier's facts);
    /// sealed into boxed slices at [`Builder::finish`].
    augmentations: Vec<AugmentDecl>,
    /// The augmentation-target kind rows (top-level executable accessor
    /// faces, variable finality, per-constructor const/factory faces, named
    /// mixin applications); sealed at [`Builder::finish`].
    decl_kinds: Vec<AugTarget>,
    /// The last completed type annotation's span (parallel to
    /// [`Builder::armed_ty`]): a type-variable bound's row anchor, a
    /// formal's type-mismatch anchor.
    armed_ty_range: Option<SourceRange>,
    /// The declaration currently being captured is an `augment` form: its
    /// second-declaration collision is the augmentation verifier's business
    /// (an augment of an existing name is not a `duplicate_definition`).
    declaring_augment: bool,
    /// An `augment` executable (member or top-level) is open; its staged
    /// facts drain into a finished [`AugmentDecl`] at the end event.
    pending_aug: Option<PendingAug>,
    /// The current type-variable group's name-token spans, parallel to
    /// [`Builder::type_var_group`]; a header or executable augment takes its
    /// type-parameter rows from here.
    type_var_ranges: Vec<SourceRange>,
    /// The current type-variable group's bound spans, parallel to
    /// [`Builder::type_var_bounds`] (`None` = unbounded).
    type_var_bound_ranges: Vec<Option<SourceRange>>,
    /// The last closed depth-1 type-variable group's `>` span (the header
    /// group's close feeds a container augment's capture, an executable's
    /// its own rows).
    type_group_close: Option<SourceRange>,
    /// A class-family header is open (`with`/`implements` type names route
    /// to [`Builder::header_interfaces`]).
    in_class_header: bool,
    /// The header's clause type names buffered since the last clause
    /// boundary, with each name's source offset; the clause events
    /// (`handle_class_with_clause` / `handle_mixin_on` / `handle_implements`,
    /// ...) split it into the event-attributed clause names and
    /// [`Builder::header_residue`].
    header_interfaces: Vec<(StringId, u32)>,
    /// The header window's completed type trees, buffered at
    /// [`DeclarationCollector::handle_type`] beside
    /// [`Builder::header_interfaces`] (one tree per buffered name — the
    /// same annotation). The clause commits and the superclass commit pair
    /// each claimed name to the tree whose span covers the name's offset
    /// and intern its written arguments into the container's parallel
    /// clause-args columns; a tree no commit claims (recovery residue,
    /// head overflow) drops with its name — the columns keep
    /// [`ArgListId::EMPTY`] for it, never wrong arguments.
    header_trees: Vec<TypeTree>,
    /// Header-window type names no clause event claimed: the `extends`
    /// overflow the oracle throws away (`ast_builder.dart:3972-3982`) and
    /// recovery residue. Committed to the open container's
    /// [`Container::header_residue`] at the boundary events; never a
    /// super-face.
    header_residue: Vec<StringId>,
    /// The open container's header window is still open (`begin_*_declaration`
    /// through the body-open event): the extension on-type latch and the
    /// extension-type primary-formal capture read it.
    header_capture_open: bool,
    /// The extension on-clause type name latched in the open header window
    /// (the first honest `handle_type` name); consumed at
    /// [`Builder::close_container`] into the [`ExtensionFace`].
    extension_on_type: Option<StringId>,
    /// The latched on-type was written nullable (`on C?`) — the capture
    /// rides the completing `handle_type` question token.
    extension_on_type_nullable: bool,
    /// The on-clause's full interned type (arguments included): the
    /// type-capture window's `armed` pair converts at the header's close —
    /// the on-type is always the last completed type of an extension
    /// header. `None` until the body-open (or no-body) event takes it.
    extension_on_ty: Option<Ty>,
    /// The extension's type-parameter bounds (`Ty::Dynamic` for an absent
    /// bound — the Dart reading of unbounded); taken from the type-var
    /// group's own bounds buffer at the container's open and consumed into
    /// the [`ExtensionFace`] at the close. The parallel spellings live on
    /// the open container ([`OpenContainer::type_param_names`]) — every
    /// container kind keeps them for the receiver-instantiation pairing,
    /// the extension close hands them to the application face.
    /// The open field group's `abstract`/`external` modifiers (`begin_fields`
    /// latches, `end_fields` clears).
    field_abstract: bool,
    field_external: bool,
    /// The field group's `final` modifier (the abstract-field setter split).
    field_final: bool,
    /// The field group's `const` keyword span (`begin_fields` latches,
    /// `end_fields`/`end_top_level_fields` clears) — the real const bit
    /// upstream `fieldFragment.isConst` / `topLevelVariableFragment.isConst`
    /// carries, kept apart from `field_final` (which folds `const` in for
    /// the induced-setter face) so the augmentation const checks never read
    /// a `final` proxy.
    field_const: Option<SourceRange>,
    /// The field group's `covariant` keyword (`begin_fields` latches,
    /// `end_fields`/`end_top_level_fields` clears) — upstream
    /// `fieldFragment.isExplicitlyCovariant`; it lands on
    /// [`MemberEntry::covariant`], which the induced-setter faces read.
    field_covariant: bool,
    /// The field group's `late` modifier: `late final` declares a setter
    /// only while the declarator has no initializer (the induced-accessor
    /// fact `field.definesSetter` reads, upstream
    /// member_duplicate_definition_verifier.dart:128-149).
    field_late: bool,
    /// The field group's `augment` keyword span (`begin_fields` latches,
    /// `end_fields`/`end_top_level_fields` clears) — every group member is
    /// an augmentation declaration.
    field_augment: Option<SourceRange>,
    /// The field group's written type annotation span (latched with the
    /// group type at the first name).
    field_group_ty_range: Option<SourceRange>,
    /// The current field group's static bit (`None` = no group open).
    field_static: Option<bool>,
    pending_member: Option<PendingMember>,
    pending_top: Option<PendingTop>,
    pending_typedef: Option<PendingTypedef>,
    /// A constructor or factory is open (`begin_constructor`/
    /// `begin_factory` .. their end events): its name event captures the
    /// unnamed/named shape; the end settles the capture.
    ctor_open: Option<CtorCapture>,
    /// The open constructor/factory wrote `const` (drained at the end into
    /// the constructor's own target-kind row).
    pending_ctor_const: Option<bool>,
    /// The `external` keyword on the factory head in flight — a complete
    /// fragment for the factory-body completeness check (#3201).
    pending_ctor_external: bool,
    /// The formal parameter under capture inside an `augment` executable:
    /// its start span and the `covariant`/`required` keyword spans, latched
    /// at `begin_formal_parameter`, drained at `end_formal_parameter`.
    aug_formal_start: Option<(SourceRange, Option<SourceRange>, Option<SourceRange>)>,
    /// The current augment formal's `=`/`:` separator span — latched at
    /// `handle_valued_formal_parameter` while an `augment` declaration's
    /// depth-1 formal is open, drained into
    /// [`AugmentFormal::default_separator`] at `end_formal_parameter`.
    aug_default_separator: Option<SourceRange>,
    /// A factory declaration is open (`begin_factory`..`end_factory`): its
    /// name event is a constructor shape, not a method one.
    factory_ctor_open: bool,
    /// The `factory` keyword's span of the constructor head in flight — the
    /// base of the constructor row's `head_range` anchor.
    factory_kw_range: Option<SourceRange>,
    /// A mismatched factory selector (`factory H` in `class G`) latched at
    /// the name event — `end_factory` registers it unless a `.name`
    /// continuation already did (`factory G.named` keeps only `named`).
    factory_ctor_head: Option<StringId>,
    /// The open constructor's formal-parameter capture: its lookup spelling
    /// (the class-name token at `begin_constructor` — the unnamed face's
    /// key — rewritten to the selector at the continuation event) and the
    /// depth-0 group once it closes. `attach_formals` fills it first-wins
    /// (a body closure's own group is a no-op); `end_constructor` flushes
    /// it into the open container's `ctor_formals`.
    pending_ctor_formals: Option<(StringId, Option<Box<Formals>>)>,
    /// The constructor's own metadata star, claimed at
    /// `begin_constructor`/`begin_factory` (the star precedes the
    /// declaration's name); flushed into the model's `ctor_annotations`
    /// side-map at the end event under the SAME lookup spelling the
    /// formal table seals on (the selector for `A.named`, the class name
    /// for the unnamed face — `note_constructor_continuation` rewrites it
    /// exactly like the formals key). Constructors carry no
    /// [`MemberEntry`], so the star joins beside the container face.
    pending_ctor_annotations: Vec<Annotation>,
    /// The metadata star latched at the current depth-1 formal parameter's
    /// own `begin` — `end_formal_parameter` drains it into the
    /// `formal_annotations` side-map under the resolved owner join. Empty
    /// outside a formal that claimed a star (a formal's own pending
    /// buffer is separate so a local annotation inside a default never
    /// reaches the declaration face).
    formal_param_annotations: Vec<Annotation>,
    /// Formal-nesting depth; the executable's own group is depth 1.
    formal_depth: u32,
    /// The open default-value expression's nesting depth
    /// (`begin_formal_parameter_default_value_expression` raises,
    /// `end_formal_parameter_default_value_expression` lowers). Type
    /// references inside a default (`this.headers = const <String,
    /// String>{}`) are expression type arguments, never the formal's
    /// annotation — arming them would leave the literal's last type
    /// argument in the armed slot the formal's take consumes.
    formal_default_depth: u32,
    positional_formals: Vec<Formal>,
    named_formals: Vec<Formal>,
    /// The open parameter list's name scope — ONE
    /// `_FormalParameterDuplicateIdentifierScope` per list, shared across
    /// the positional and named sections (upstream
    /// `duplicate_definition_verifier.dart` `checkParameters`). Each entry
    /// is `(name, wildcard-shaped, field-formal)`: a wildcard-shaped `_`
    /// never reports under the wildcard-variables feature but does without
    /// it, so the capture parks that row in the wildcard log instead of the
    /// hard duplicate log (`record_wildcard_duplicate`), and the
    /// field-formal bit (`this.x`) decides the pair row's code — the scope
    /// keeps the FIRST claim, so a later collision reads its bit off that
    /// entry rather than off the immediate predecessor.
    formal_scope: Vec<(StringId, bool, bool)>,
    /// The current type-parameter list's nesting depth (the executable's
    /// own list is depth 1).
    type_group_depth: u32,
    /// The open type-argument group's nesting depth (`begin_type_arguments`
    /// raises, `end_type_arguments` lowers; the parser emits them as
    /// balanced pairs per `<...>` group, nested groups recursing).
    /// Identifiers inside a group are argument positions, never header
    /// clause faces.
    type_arg_depth: u32,
    /// Names in the current depth-1 type-parameter list (`duplicate_definition`
    /// compares per list, `duplicate_definition_verifier.dart:124-135`).
    type_var_group: Vec<StringId>,
    /// The group's declared bounds, parallel to [`Builder::type_var_group`]
    /// (`Dynamic` placeholder at `begin_type_variable`, the variable's
    /// written bound latched at its `end_type_variable` — the bound
    /// re-parses just before that event, so the armed pair is it). Every
    /// `type_var_group` mutation mirrors here, and a group without a bound
    /// leaves its slot at `Dynamic`.
    type_var_bounds: Vec<Ty>,
    /// The group's written variance modifiers, parallel to
    /// [`Builder::type_var_group`] (`None` = no modifier written, the
    /// legacy covariance default). Every `type_var_group` mutation mirrors
    /// here; the variable's modifier token lands at its `end_type_variable`,
    /// a modifier-less parameter keeps the `None` placeholder its
    /// `begin_type_variable` slot was pushed with.
    type_var_variances: Vec<Option<Variance>>,
    /// The outer `<>` groups' pending state, saved when a nested group
    /// opens inside a bound (`class C<X extends T Function<T extends
    /// num>(T)>` — the inner `<>` clobbers the outer buffers without it,
    /// #3748). Pushed at `begin_type_variables` (depth > 1), popped at
    /// `end_type_variables` back into the five per-group buffers it took.
    type_var_saved: Vec<TypeVarFrame>,
    /// Count of the open depth-1 type-parameter list.
    type_param_count: u16,
    /// A depth-1 count that closed before its declaration's container
    /// opened: class/mixin/enum/extension headers parse their type
    /// variables before `begin_*_declaration` (official
    /// `parseClassOrNamedMixinApplication`), so the count carries here and
    /// [`Builder::open_container`] consumes it.
    header_type_params: u16,
    /// A class header is open (container opened, `extends` clause not yet
    /// committed): type references buffer as the superclass candidate. The
    /// official order parses the supertype before `handle_class_extends`
    /// (`parser_impl.dart` `parseClassExtendsSeenExtendsClause`), so the
    /// name can only be captured while the header is open.
    header_super_open: bool,
    super_candidate: Option<(StringId, u32)>,
    /// Set once the pending executable's header is past its type-parameter
    /// position (formals began, or none exist); body declarations must not
    /// touch the header's counts.
    executable_header_done: bool,
    /// The armed declared type (`handle_type`/`handle_void_keyword` arm,
    /// `handle_no_type` disarms).
    armed_ty: Option<Ty>,
    /// The completed written-type tree of the current annotation (the
    /// shared #610 capture, #728): armed beside [`Builder::armed_ty`] at
    /// `handle_type`, consumed with it — the only pool-intern entry.
    armed_tree: Option<TypeTree>,
    /// The open annotation-site capture: one [`TreeSink`] fed by the
    /// type events while an annotation's argument group is open.
    capture: Option<TreeSink>,
    /// The record level's node count at the open field entry — the hole
    /// latch [`TreeSink::record_entry_end`] checks against.
    record_entry_mark: usize,
    /// The open record-type annotation's nesting depth
    /// (`begin_record_type` raises, `end_record_type` lowers). Identifiers
    /// inside are record field types, never header clause faces — a
    /// record-typed `on (int i, String s)` is a parser recovery upstream
    /// (`expected_named_type`), and the element's constraint list drops the
    /// whole head (`_toInterfaceTypeList`'s `whereType<InterfaceType>`,
    /// upstream Dart SDK source, types_builder.dart:47-53), so the field
    /// names must not reach the clause buffer.
    record_type_depth: u32,
    /// The type head awaiting its argument group (`List` of `List<int>`),
    /// armed at the `TypeReference` identifier and consumed at
    /// `begin_type_arguments` or the head's own completion.
    pending_type_head: Option<(StringId, SourceRange)>,
    /// An enum element's implicit constructor reference is open
    /// (`handle_no_type_name_in_constructor_reference` arms it — the event
    /// only fires inside enum elements — `end_constructor_reference`
    /// disarms): while set, the element's written type-argument group
    /// builds the constant's declared instantiation `E<args>` for
    /// [`MemberEntry::var_ty`] (upstream `enumField.type`,
    /// `AnalyzerEnumOperations.getEnumElementType`), the fact the
    /// generic-enum exhaustiveness split filters on.
    enum_const_ref: bool,
    /// The open prefixed annotation heads awaiting their completing
    /// `handle_type` (`ast` and `AstNode` of `ast.AstNode?`), innermost
    /// last: each prefix latches at its `PrefixedTypeReference` identifier
    /// (id + name + token range), the continuation fills the innermost
    /// entry at `TypeReferenceContinuation`. The completion carries the
    /// prefix token as its head — [`Builder::join_qualified`] rewrites the
    /// armed spelling to the dot-joined qualified name, the intern table's
    /// one-head form (`note_annotation_segment`'s idiom; upstream resolves
    /// `prefix.Name` through the import namespace as one node — upstream
    /// Dart SDK source, pkg/analyzer/lib/src/dart/ast/ast.dart). The prefix
    /// range also arms the argument-group head (`p.M<int>` —
    /// `begin_type_arguments` reads [`Builder::pending_type_head`] before
    /// the group opens).
    ///
    /// A stack, not a slot: a prefixed type argument (`core.int` inside
    /// `core.List<core.int>`) latches and completes INSIDE the outer head's
    /// group, before the outer completion fires — a single slot let the
    /// inner prefix overwrite the outer entry, the outer completion fell
    /// back to the bare prefix spelling, and its sealed group node stood
    /// beside a stray `core` leaf (a dropped two-root tree, or a poisoned
    /// function level). Bounded by [`MAX_OPEN_QUALIFIED`].
    pending_qualified: Vec<(
        TokenId,
        StringId,
        StringId,
        Option<SourceRange>,
        SourceRange,
    )>,
    /// The latched declared type of the open field group.
    field_group_ty: Option<Ty>,
    /// The metadata star of the declaration that opens next, in written
    /// order (`crate::model::Annotation`). Sealed at `end_metadata`,
    /// claimed by the declaration it precedes — a container open, a member
    /// begin (`begin_method`), an enum-value name, a field group latch, or
    /// a top-level executable/typedef (`begin_top_level_method` /
    /// `begin_typedef` ride the same pending buffer — the star still
    /// binds to the declaration it directly precedes) — and dropped at
    /// every other declaration boundary: annotations bind to the
    /// declaration they directly precede.
    pending_annotations: Vec<Annotation>,
    /// The open field group's metadata star, latched at `begin_fields` (the
    /// group's star precedes the group, not its first name) and copied into
    /// every [`MemberEntry`] the group's names build (`@meta int a, b;`
    /// annotates both). Cleared at the group's end; the top-level-variable
    /// branch reads the same latch — a top-level variable group's star is
    /// the declaration's, not a member's.
    field_annotations: Vec<Annotation>,
    /// The annotation being parsed (open between `begin_metadata` and
    /// `end_metadata`): the head name latches at `MetadataReference`,
    /// qualified segments join, `end_metadata` seals the entry. `None`
    /// outside a metadata star at top level.
    open_annotation: Option<Annotation>,
    /// The formal-parameter metadata stars of the unit's executables, keyed
    /// by the owner's dot-joined one-head spelling — a top-level `f` under
    /// its name, a member `m` of container `C` under `C.m`, a constructor
    /// under `C.<key>` with `ctor_formals`'s key — to each formal's name,
    /// to that formal's star (the `deprecated_member_use` parameter face's
    /// model side; upstream `element_usage_detector.dart`'s
    /// `_visitParametersAndArguments` pairs the call site's labels against
    /// the declaration's own table). Side-map, not a [`Formal`] column —
    /// the `Copy` formal shape is field-frozen by foreign literal
    /// constructions.
    formal_annotations: NameMapBuilder<NameMapBuilder<Box<[crate::model::Annotation]>>>,
    /// The constructor and factory metadata stars of the unit's containers,
    /// keyed by `ctor_formals`/`factory_formals`'s lookup spelling (the
    /// selector for `A.named`, the container's name for the unnamed face):
    /// container name → key → the star. Constructors carry no
    /// [`MemberEntry`] row, so their star joins the model beside
    /// [`Container::annotations`] — the deprecated named-constructor face's
    /// model side (upstream anchors on the creation's constructor-name
    /// element).
    ctor_annotations: NameMapBuilder<NameMapBuilder<Box<[crate::model::Annotation]>>>,
    /// The `library` directive's own metadata star (`@deprecated library
    /// lib;`): the whole-file frontier the member-use reporter reads —
    /// upstream's `ElementUsageFrontierDetector` pushes the LIBRARY
    /// element's tags onto the same sticky stacks as every declaration's,
    /// so a deprecated library silences the tag across its whole unit
    /// (upstream `element_usage_frontier_detector.dart`'s
    /// `pushElement(_currentLibrary)` — `best_practices_verifier.dart:166`).
    library_annotations: Vec<Annotation>,
}

impl<'src, 'tab> Builder<'src, 'tab> {
    fn new(source: &'src str, tokens: &'tab TokenTable, strings: &'src StringTable) -> Self {
        Self {
            source,
            tokens,
            strings,
            type_args: ArgPool::default(),
            decls: NameMapBuilder::default(),
            const_creations: NameMapBuilder::default(),
            top_const_group: false,
            named_containers: NameMapBuilder::default(),
            element_ctors: FxHashMap::default(),
            containers: Vec::new(),
            member_scopes: Vec::new(),
            top_setters: NameMapBuilder::default(),
            container_order: Vec::new(),
            decl_order: Vec::new(),
            extension_faces: Vec::new(),
            duplicates: Vec::new(),
            wildcard_dups: Vec::new(),
            arity_violations: Vec::new(),
            anon_methods: Vec::new(),
            pending_anon: Vec::new(),
            augmentations: Vec::new(),
            decl_kinds: Vec::new(),
            armed_ty_range: None,
            declaring_augment: false,
            pending_aug: None,
            type_var_ranges: Vec::new(),
            type_var_bound_ranges: Vec::new(),
            type_group_close: None,
            in_class_header: false,
            header_interfaces: Vec::new(),
            header_trees: Vec::new(),
            header_residue: Vec::new(),
            header_capture_open: false,
            extension_on_type: None,
            extension_on_type_nullable: false,
            extension_on_ty: None,
            field_abstract: false,
            field_external: false,
            field_final: false,
            field_const: None,
            field_covariant: false,
            field_late: false,
            field_augment: None,
            field_static: None,
            pending_member: None,
            pending_top: None,
            pending_typedef: None,
            ctor_open: None,
            pending_ctor_const: None,
            pending_ctor_external: false,
            aug_formal_start: None,
            aug_default_separator: None,
            factory_ctor_open: false,
            factory_kw_range: None,
            factory_ctor_head: None,
            pending_ctor_formals: None,
            pending_ctor_annotations: Vec::new(),
            formal_param_annotations: Vec::new(),
            formal_depth: 0,
            formal_default_depth: 0,
            positional_formals: Vec::new(),
            named_formals: Vec::new(),
            formal_scope: Vec::new(),
            type_group_depth: 0,
            type_arg_depth: 0,
            type_var_group: Vec::new(),
            type_var_bounds: Vec::new(),
            type_var_variances: Vec::new(),
            type_var_saved: Vec::new(),
            type_param_count: 0,
            header_type_params: 0,
            header_super_open: false,
            super_candidate: None,
            executable_header_done: false,
            armed_ty: None,
            armed_tree: None,
            capture: None,
            record_entry_mark: 0,
            record_type_depth: 0,
            pending_type_head: None,
            enum_const_ref: false,
            pending_qualified: Vec::new(),
            field_group_ty: None,
            field_group_ty_range: None,
            pending_annotations: Vec::new(),
            field_annotations: Vec::new(),
            open_annotation: None,
            formal_annotations: NameMapBuilder::default(),
            ctor_annotations: NameMapBuilder::default(),
            library_annotations: Vec::new(),
        }
    }

    /// The token's name and span, `None` for parser-inserted synthetic tokens
    /// (which are not in the table and carry no honest name).
    fn capture_name(&self, token: Token) -> Option<(StringId, SourceRange)> {
        let range = token.range;
        self.name_of(token).map(|name| (name, range))
    }

    /// The named segment of an open constructor (`A.named` keeps `named`).
    /// A qualified non-constructor name is invalid Dart — ignored. The
    /// `.new` selector IS the unnamed constructor's canonical spelling
    /// (`class C { C.new(); }` keeps `C()` callable; `factory C.new()`
    /// likewise) — it flags the unnamed face instead of registering a
    /// named selector.
    fn note_constructor_continuation(&mut self, name: Option<StringId>) {
        if let Some(capture) = &mut self.ctor_open
            && let Some(name) = name
        {
            capture.has_unnamed = false;
            if self.strings.resolve(name) == "new" {
                capture.has_unnamed = true;
            } else {
                capture.named.push(name);
            }
        }
        // The formal table's lookup key follows the selector: the unnamed
        // face's class-name key (set at `begin_constructor`) is rewritten
        // before any formal can fire (the selector precedes the parameter
        // list in the header). The `.new` selector keeps the class-name
        // key — it names the unnamed constructor, whose creations look up
        // by the class spelling.
        if let Some(name) = name
            && self.strings.resolve(name) != "new"
            && let Some((key, _)) = &mut self.pending_ctor_formals
        {
            *key = name;
        }
    }

    /// Records a duplicate (second) declaration; the name maps keep the
    /// first entry, this log is the `duplicate_definition` surface.
    ///
    /// A declaration whose two induced-accessor claims both collide
    /// produces two IDENTICAL rows (a non-final field's getter claim and
    /// setter claim each call upstream `_checkDuplicateIdentifier`, each
    /// reports at the same name token — `int x; int x;` is two upstream
    /// diagnostics at one offset). The oracle's diagnostic pipeline
    /// dedupes same-code/same-span rows into one
    /// (member_duplicate_definition_verifier.dart:118-149 calls the
    /// check twice per variable; the emitted set carries one row), so
    /// only a back-to-back identical (name, range) repeat is absorbed —
    /// every other repeat is a real second row.
    fn record_duplicate(&mut self, name: StringId, range: SourceRange, field_formal: bool) {
        if self
            .duplicates
            .last()
            .is_some_and(|prev| prev.name == name && prev.range == range)
        {
            return;
        }
        self.duplicates.push(DuplicateDecl {
            name,
            range,
            field_formal,
        });
    }

    /// Records a duplicate whose name is the wildcard `_` (upstream
    /// `isWildcardVariable`, duplicate_definition_verifier.dart:350-360 —
    /// the variable declares nothing under the feature). The row parks in
    /// the wildcard log; the diagnose pass emits it only when the feature
    /// is off for the unit's language version. A wildcard-shaped formal is
    /// never a `this.x` formal (upstream `isWildcard`'s
    /// `FieldFormalParameterElement` exit), so the row is always a plain
    /// `duplicate_definition`.
    fn record_wildcard_duplicate(&mut self, range: SourceRange) {
        self.wildcard_dups.push(DuplicateDecl {
            name: self.strings.intern("_"),
            range,
            field_formal: false,
        });
    }

    /// Records a declaration-arity violation.
    fn record_arity(&mut self, violation: ArityViolation, range: SourceRange) {
        self.arity_violations.push(ArityDecl { violation, range });
    }

    /// Claims `bare` (the member's BARE lexeme — a setter `foo` claims
    /// `foo`, upstream keys every fragment by `nameToken.lexeme`) in the
    /// open container's instance or static duplicate scope, reporting a
    /// `duplicate_definition` when the claim collides. The transition
    /// table mirrors `_ScopeEntryGetterSetterPair`
    /// (member_duplicate_definition_verifier.dart:320-334): a lone
    /// getter accepts a lone setter into a pair (and vice versa); every
    /// other occupied claim is a duplicate. `claim` is one of
    /// `DUP_GETTER`/`DUP_SETTER`/`DUP_OTHER`; augment members never reach
    /// here (their fragments neither check nor claim, upstream :307-309).
    ///
    /// The scope lives on the ELEMENT, not the declaration
    /// (`_getElementContext(fragment.element.firstFragment)` — the oracle
    /// keys its `_InstanceElementContext` on the MERGED element's first
    /// fragment): a second non-augment container of the same name is a
    /// fresh element with a fresh scope (`class C {int x;} class C {int
    /// x;}` reports only the class-name duplicate, never a member
    /// collision), while every `augment` of one element claims into that
    /// element's pair — `class A {int foo;} augment class A {int foo;}`
    /// reports at the augment's member. [`OpenContainer::scope`] carries
    /// the resolved row.
    fn member_dup_claim(&mut self, bare: StringId, is_static: bool, claim: u8, range: SourceRange) {
        let Some(scope_index) = self.containers.last().map(|open| open.scope) else {
            return;
        };
        let scope = &mut self.member_scopes[scope_index];
        let scope = if is_static {
            &mut scope.statics
        } else {
            &mut scope.instance
        };
        let prior = match scope.entry(bare) {
            Entry::Vacant(_) => None,
            Entry::Occupied(bits) => Some(*bits),
        };
        match prior {
            None => {
                scope.insert(bare, claim);
            }
            Some(DUP_GETTER) if claim == DUP_SETTER => {
                scope.insert(bare, DUP_PAIR);
            }
            Some(DUP_SETTER) if claim == DUP_GETTER => {
                scope.insert(bare, DUP_PAIR);
            }
            _ => {
                self.record_duplicate(bare, range, false);
            }
        }
    }

    /// Whether the current declarator carries an initializer: the same
    /// declaration-site byte-scan posture as
    /// [`Self::numeric_initializer_ty`] — whitespace-skipping read from the
    /// name's byte end, `=` (not `==`, which a field group never writes in
    /// the declarator slot) means initialized, `,`/`;`/end means none.
    /// `name_end` is the name token's byte end from the token table
    /// ([`Self::byte_end_of`]).
    fn has_initializer(&self, name_end: u32) -> bool {
        let bytes = self.source.as_bytes();
        let mut i = name_end as usize;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        bytes.get(i) == Some(&b'=') && bytes.get(i + 1) != Some(&b'=')
    }

    /// Declares a top-level name, logging a duplicate when taken. An
    /// `augment` declaration never logs one **and never claims the name**:
    /// augmenting an existing name is the augmentation face's business (the
    /// oracle reports `duplicate_definition` for same-name introductions
    /// only).
    ///
    /// The refusal to claim is the declaration-scope half of the
    /// augmentation model: an `augment` fragment is a fragment of the
    /// element the introduction declares (`element.firstFragment` is the
    /// introduction, upstream Dart SDK source,
    /// pkg/_`fe_analyzer_shared` augmentation handling), so it introduces no
    /// name of its own. Claiming a vacant slot would invent a unit-local
    /// declaration for a target declared in a sibling unit of the library —
    /// the name would then resolve to the augmenting unit's own (partial)
    /// face instead of the introduction's, and an `augment` with no
    /// introduction at all would read as defined when the oracle reports
    /// `augmentation_without_declaration` and treats the name as undefined.
    ///
    /// Returns whether the name's token reported a duplicate — the
    /// `_reportedTokens` face of `checkUnit`'s
    /// `_checkDuplicateFragmentIdentifier`
    /// (duplicate_definition_verifier.dart:308-352): a top-level
    /// variable whose GETTER claim collided reports at its name token
    /// and is then absorbed for its SETTER check (the same token already
    /// reported — `int x; int x;` is one upstream row, and the second
    /// variable's induced `x=` never joins `definedSetters`). The
    /// setter-side caller reads the flag to skip that second claim.
    fn declare_top(&mut self, name: StringId, range: SourceRange, decl: TopDecl, tier: u8) -> bool {
        // The `augment` head comes first: it neither claims a vacant slot
        // nor displaces a type parameter's declaration-scoped placeholder.
        if self.declaring_augment {
            return false;
        }
        let setter_spelling = self.is_setter_spelling(name);
        match self.decls.entry(name) {
            // A type parameter's placeholder (declaration-scoped in truth)
            // never collides with a top-level declaration: the real
            // declaration takes the slot.
            Entry::Occupied(existing) if existing.kind == MicroKind::TypeParam => {
                if decl.kind != MicroKind::TypeParam {
                    self.decl_order.push(name);
                }
                self.decls.insert(name, decl);
                false
            }
            // A `name=` spelling is a top-level setter: its collision
            // surface is `top_setters` (`definedSetters`), which already
            // reported — `decls` stays the model face only.
            Entry::Occupied(_) if setter_spelling => false,
            Entry::Occupied(existing) => {
                // Read the sitting declaration's tier facts before the
                // duplicate log's `&mut self` borrow: the kind word and
                // the getter/formals bit are the whole probe.
                let sitting_kind = existing.kind;
                let sitting_getter = existing.formals.is_none();
                self.record_duplicate(name, range, false);
                // The slot answers the oracle's `LibraryDeclarations`
                // ownership, not first-in-file: the scope adds whole kind
                // lists in a fixed order and `_getters[id] ??=` keeps the
                // first add, so the earlier TIER wins regardless of source
                // position (`var M` then `mixin M` resolves `M` to the
                // variable — its induced getter is added with the getters,
                // long before the mixins). An equal or later tier keeps the
                // sitting declaration.
                if tier < self.existing_tier(name, sitting_kind, sitting_getter) {
                    self.decls.insert(name, decl);
                }
                true
            }
            Entry::Vacant(slot) => {
                if decl.kind != MicroKind::TypeParam {
                    self.decl_order.push(name);
                }
                slot.insert(decl);
                false
            }
        }
    }

    /// The claim tier of the declaration already sitting in the slot — the
    /// same order [`declare_top`] callers pass for the incoming declaration.
    /// Derived, never stored: a getter reads as `TopLevelFn` with no formal
    /// group (`formals.is_none()` — a function always latches its group), and
    /// an `Extension` decl's container row — sealed at its close, which every
    /// later claim follows — splits `extension` from `extension type` by its
    /// `ContainerKind` (the containers claim obeys the same tiers, so the row
    /// under a colliding name is always the winner's own).
    fn existing_tier(&self, name: StringId, kind: MicroKind, getter: bool) -> u8 {
        match kind {
            MicroKind::TopLevelVar => TIER_ACCESSOR,
            MicroKind::TopLevelFn if getter => TIER_ACCESSOR,
            MicroKind::TopLevelFn => TIER_FUNCTION,
            MicroKind::Enum => TIER_ENUM,
            MicroKind::Extension => match self.named_containers.get(&name) {
                Some(container) if container.kind == ContainerKind::ExtensionType => {
                    TIER_EXTENSION_TYPE
                }
                _ => TIER_EXTENSION,
            },
            MicroKind::TypeAlias => TIER_TYPE_ALIAS,
            MicroKind::Mixin => TIER_MIXIN,
            MicroKind::Class => TIER_CLASS,
            // `Prefix` never enters `decls`; `TypeParam` occupants take the
            // earlier arm. A defensive fallback would only hide a real bug.
            MicroKind::TypeParam | MicroKind::Prefix => u8::MAX,
        }
    }

    /// Whether the spelling is a setter's `name=` lookup spelling.
    fn is_setter_spelling(&self, name: StringId) -> bool {
        self.strings.resolve(name).ends_with('=')
    }

    /// The setter-side half of the top-level duplicate check (upstream
    /// `checkUnit`'s `definedSetters`, `duplicate_definition_verifier.dart`
    /// :116-307): `spelling` is the `name=` lookup spelling. A non-final
    /// top-level variable claims its induced `name=` setter here
    /// alongside its `decls` getter claim; a real `set name` collides
    /// with that claim — or with a real setter already claimed — and
    /// reports under the `name=` spelling (the oracle's `lookupName`,
    /// which renders `f=`). An `augment` declaration neither checks nor
    /// claims.
    fn declare_top_setter(&mut self, spelling: StringId, range: SourceRange) {
        if self.declaring_augment {
            return;
        }
        match self.top_setters.entry(spelling) {
            Entry::Occupied(()) => {
                self.record_duplicate(spelling, range, false);
            }
            Entry::Vacant(slot) => {
                slot.insert(());
            }
        }
    }

    /// The token's text, `None` for parser-inserted synthetic tokens (which
    /// are not in the table and carry no honest name).
    fn name_of(&self, token: Token) -> Option<StringId> {
        self.tokens
            .get(token.id as usize)
            .map(|t| self.strings.intern(&self.source[t.byte_range()]))
    }

    /// The token's lexeme end as a byte offset — the anchor the byte
    /// scanners below (`numeric_initializer_ty` and kin) index
    /// `source.as_bytes()` from. The token table carries every handle's
    /// byte projection (scanned and parser-inserted alike), so this is
    /// O(1) on any source; converting the event's UTF-16 range instead
    /// walks the unit head on every call (O(file) per field name —
    /// quadratic over a large generated file).
    fn byte_end_of(&self, token: Token) -> u32 {
        self.tokens
            .get(token.id as usize)
            .map_or(token.range.end(), |scanned| scanned.byte_range().end as u32)
    }

    /// The token's own span (the parser's UTF-16 projection of the token —
    /// recovery synthetics carry the parser's chosen fallback span).
    fn span_of(&self, token: Token) -> SourceRange {
        token.range
    }

    /// The scanner kind behind a span; `None` for a token outside the table
    /// (the parser's own synthetic boundary spans).
    fn kind_of(&self, token: Token) -> Option<TokenKind> {
        self.tokens.get(token.id as usize).map(|t| t.kind)
    }

    /// The variance reading of the parser's modifier token: the keyword a
    /// class/enum/mixin type-parameter declaration wrote before the name
    /// (`in`/`out`/`inout`), or `None` (the legacy covariance default) when
    /// it wrote none. A token outside the table cannot reach here — the
    /// parser only records a scanned keyword in this slot — so an absent or
    /// unresolvable token lands on the default, the direction that never
    /// invents a rejection.
    fn variance_of(&self, token: Option<Token>) -> Option<Variance> {
        match token.and_then(|token| self.kind_of(token)) {
            Some(TokenKind::Keyword(Keyword::In)) => Some(Variance::Contravariant),
            Some(TokenKind::Keyword(Keyword::Inout)) => Some(Variance::Invariant),
            Some(TokenKind::Keyword(Keyword::Out)) => Some(Variance::Covariant),
            _ => None,
        }
    }

    /// Whether the span names an identifier-shaped slot — an identifier or a
    /// keyword (a keyword still occupies a name slot; the parser's junk
    /// slots — a `,`, a closer, a literal — do not).
    fn names_a_slot(&self, token: Token) -> bool {
        matches!(
            self.kind_of(token),
            Some(TokenKind::Identifier | TokenKind::Keyword(_))
        )
    }

    /// Zips the type-variable group's parallel buffers into the augment
    /// capture's rows: names and bounds from the taken group, spans from the
    /// range buffers (drained — they belong to this group only).
    fn zip_type_var_rows(&mut self, names: &[StringId], bounds: &[Ty]) -> Vec<AugmentTypeParam> {
        let ranges = std::mem::take(&mut self.type_var_ranges);
        let bound_ranges = std::mem::take(&mut self.type_var_bound_ranges);
        names
            .iter()
            .enumerate()
            .filter_map(|(index, &name)| {
                let name_range = ranges.get(index).copied()?;
                let bound = match (bounds.get(index), bound_ranges.get(index)) {
                    (Some(ty), Some(Some(range))) if *ty != Ty::Dynamic => Some((*ty, *range)),
                    _ => None,
                };
                Some(AugmentTypeParam {
                    name,
                    name_range,
                    bound,
                })
            })
            .collect()
    }

    /// The prefixed annotation's one-head spelling: the completing
    /// `handle_type` carries the PREFIX token as its head, so the armed
    /// `Ty` would read `ast` and drop the continuation — the projection
    /// scar commit 87c65d96 gated downstream. When the completion's token
    /// is the latched prefix, the armed spelling becomes the dot-joined
    /// qualified name (`ast.AstNode`) instead — the intern table's
    /// one-head form (`note_annotation_segment`'s idiom). A synthetic
    /// continuation (recovery fired no honest name) keeps the prefix-only
    /// spelling, the under-report direction. A non-matching completion (a
    /// type argument's head completing inside the qualified type's own
    /// `<...>`) leaves every latch for its own head. A matching completion
    /// closes its entry together with any entry above it — an inner prefix
    /// whose completion never fired (a recovery shape) cannot outlive the
    /// head that encloses it.
    /// Returns the joined qualified spelling plus the continuation token's
    /// range — the prefix head's `handle_type` extends the armed range to
    /// the continuation's end so a `p.T` anchor spans the whole written
    /// `TypeAnnotation`, matching the oracle's node extent.
    fn join_qualified(&mut self, name: Token) -> Option<(StringId, Option<SourceRange>)> {
        let at = self
            .pending_qualified
            .iter()
            .rposition(|&(prefix_id, ..)| prefix_id == name.id)?;
        let (_, prefix, cont, cont_range, _) = self.pending_qualified[at];
        self.pending_qualified.truncate(at);
        (prefix != StringId::NONE && cont != StringId::NONE).then(|| {
            let joined = format!(
                "{}.{}",
                self.strings.resolve(prefix),
                self.strings.resolve(cont)
            );
            (self.strings.intern(&joined), cont_range)
        })
    }

    fn setter_spelling(&self, name: StringId) -> StringId {
        let setter = format!("{}=", self.strings.resolve(name));
        self.strings.intern(&setter)
    }

    /// The armed declared type, or [`Ty::UNKNOWN`] when the head had none.
    ///
    /// This is the pool's only intern entry: a captured argument tree
    /// interns here, at the moment a declaration consumes the annotation —
    /// never for body noise, never after `collect` returns (the pools are
    /// capture-immutable once [`FileElements`] is `Arc`-shared). The
    /// conversion is bottom-up (model.rs:243-246, `into_ty` the working
    /// reference): each argument subtree becomes a [`Ty`] first, then the
    /// outer list interns. A poisoned tree or a group-less head stays
    /// argument-less — the under-report direction.
    fn take_armed(&mut self) -> Ty {
        let tree = self.armed_tree.take();
        let ty = self.armed_ty.take().unwrap_or(Ty::UNKNOWN);
        match (ty, tree) {
            (Ty::Named { name, nullable, .. }, Some(tree))
                if !tree.poisoned && !tree.args.is_empty() =>
            {
                self.named_from_tree(name, nullable, tree)
            }
            (_, Some(tree)) if tree.record.is_some() && !tree.poisoned => {
                self.record_from_tree(tree)
            }
            (_, Some(tree)) if tree.function.is_some() && !tree.poisoned => {
                self.function_from_tree(tree)
            }
            _ => ty,
        }
    }

    /// Builds `name<...args...>` from a captured tree: the arguments
    /// convert first (left-to-right source order, inner lists interned by
    /// the recursion), then the outer list interns canonically.
    fn named_from_tree(&mut self, name: StringId, nullable: bool, tree: TypeTree) -> Ty {
        let args: Vec<Ty> = tree.args.into_iter().map(|arg| self.arg_ty(arg)).collect();
        self.type_args.named(name, nullable, &args)
    }

    /// Builds a record `Ty` from a captured record tree: each field tree
    /// converts through [`Self::arg_ty`], except a comma-hole leaf
    /// (`head == StringId::NONE` — the recovery splices an `InvalidType`
    /// field, upstream `pkg/analyzer`'s record conversion), which rides
    /// the list as [`Ty::Unknown`].
    fn record_from_tree(&mut self, tree: TypeTree) -> Ty {
        let (positional, named) = tree.record.expect("record arm gated");
        let positional: Vec<Ty> = positional
            .into_iter()
            .map(|field| self.record_field_ty(field))
            .collect();
        let named: Vec<(StringId, Ty)> = named
            .into_iter()
            .map(|(name, field)| (name, self.record_field_ty(field)))
            .collect();
        self.type_args.record(&positional, &named, tree.nullable)
    }

    fn record_field_ty(&mut self, tree: TypeTree) -> Ty {
        if tree.head == StringId::NONE {
            return Ty::Unknown;
        }
        self.arg_ty(tree)
    }

    /// Builds a function `Ty` from a captured function tree: the return
    /// tree converts through [`Self::arg_ty`] (`None` is the bare
    /// `Function(...)` head's implicit `dynamic`), each formal tree the
    /// same way, the signature's own type-parameter group with it (#2878
    /// — the written names and bounds intern beside the shape, the same
    /// column the diagnose-side capture carries), then the shape interns
    /// canonically.
    fn function_from_tree(&mut self, tree: TypeTree) -> Ty {
        let fn_tree = tree.function.expect("function arm gated");
        let ret = fn_tree.ret.map_or(Ty::Dynamic, |ret| self.arg_ty(*ret));
        let positional: Vec<Ty> = fn_tree
            .positional
            .into_iter()
            .map(|formal| self.arg_ty(formal))
            .collect();
        let named: Vec<(StringId, Ty)> = fn_tree
            .named
            .into_iter()
            .map(|(name, formal)| (name, self.arg_ty(formal)))
            .collect();
        let type_params: Vec<(StringId, Option<Ty>)> = fn_tree
            .type_params_named
            .into_iter()
            .map(|(name, bound)| (name, bound.map(|b| self.arg_ty(b))))
            .collect();
        // The written required/optional split joins the interned identity —
        // the same column the diagnose-side capture seals at its own
        // `end_function_type`, so both producers of one spelling share a
        // slot while `int Function(int)` and `int Function([int])` never do.
        self.type_args.function_generic_required(
            &type_params,
            fn_tree.required_positional,
            ret,
            &positional,
            &named,
            tree.nullable,
        )
    }

    /// One argument subtree. The head canonicalizes exactly like the
    /// annotation head ([`DeclarationCollector::handle_type`]'s match —
    /// `dynamic`/`void`/`Null` keep their dedicated [`Ty`] shapes); a
    /// subtree with arguments recurses, a leaf stays pool-free. A nested
    /// function shape converts through its own arm (a poisoned one
    /// suppresses to [`Ty::Unknown`]).
    fn arg_ty(&mut self, tree: TypeTree) -> Ty {
        if tree.function.is_some() {
            if tree.poisoned {
                return Ty::Unknown;
            }
            return self.function_from_tree(tree);
        }
        // A hole leaf (`head == StringId::NONE` — `record_entry_end`'s
        // recovery splice for `(int, ,)` and any other unnamed node that
        // reached an argument slot) maps to `Unknown`, the InvalidType
        // reading [`Self::record_field_ty`] already applies. A nested
        // record node converts through its own arm the same way.
        if tree.head == StringId::NONE {
            return match tree.record {
                Some(_) if !tree.poisoned => self.record_from_tree(tree),
                _ => Ty::Unknown,
            };
        }
        match self.strings.resolve(tree.head) {
            "dynamic" => Ty::Dynamic,
            "void" => Ty::Void,
            "Null" => Ty::Null,
            _ => self.named_from_tree(tree.head, tree.nullable, tree),
        }
    }

    /// The field group's declared type: latched at the group's first name,
    /// reused by its remaining names (`int a, b`).
    fn field_group_ty(&mut self) -> Ty {
        if self.field_group_ty.is_none() {
            self.field_group_ty = Some(self.take_armed());
            self.field_group_ty_range = self.armed_ty_range.take();
        }
        self.field_group_ty.expect("latched above")
    }

    /// The primitive face of an unannotated declarator's initializer when
    /// the whole initializer is an arithmetic expression over numeric
    /// literals — the declaration-site inference the oracle runs
    /// (`static const kDefaultBufferSize = 1024 * 1024` answers `int`,
    /// `final half = 1.5 * size` answers `double`). The byte scan after
    /// the name accepts only numeric literals and the arithmetic operator
    /// spellings up to the `;`/`,` that closes the declarator; any other
    /// token (an identifier, a string, a member access — the run's own
    /// shape decides validity) keeps the unknown face, the under-report
    /// direction for initializers this face cannot read.
    fn numeric_initializer_ty(&self, name_end: u32) -> Option<Ty> {
        let bytes = self.source.as_bytes();
        let mut i = name_end as usize;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            return None;
        }
        i += 1;
        let mut saw_literal = false;
        let mut saw_double = false;
        loop {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            match bytes.get(i)? {
                b';' | b',' => break,
                b'+' | b'-' | b'*' | b'/' | b'%' | b'~' | b'|' | b'^' | b'&' | b'(' | b')' => {
                    i += 1;
                }
                b'<' | b'>' => {
                    let run = bytes[i..]
                        .iter()
                        .take_while(|&&b| b == b'<' || b == b'>')
                        .count();
                    if run > 3 {
                        return None;
                    }
                    i += run;
                }
                b'0'..=b'9' => {
                    let start = i;
                    while i < bytes.len()
                        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.'))
                    {
                        i += 1;
                    }
                    match numeric_literal_shape(&bytes[start..i])? {
                        LiteralShape::Int => saw_literal = true,
                        LiteralShape::Double => {
                            saw_literal = true;
                            saw_double = true;
                        }
                    }
                }
                _ => return None,
            }
        }
        if !saw_literal {
            return None;
        }
        let name = if saw_double { "double" } else { "int" };
        Some(Ty::named(self.strings.intern(name)))
    }

    /// The face of an unannotated declarator whose initializer is a typed
    /// collection literal — `final _commands = <String, Command<T>>{};`
    /// declares `Map<String, Command<T>>` (the literal's written
    /// arguments ARE its inference; every use site's member table then
    /// carries the face). The same declaration-site byte-scan posture as
    /// [`Self::numeric_initializer_ty`]: a conservative type grammar
    /// (dot-joined identifiers, nested angle groups, trailing `?`)
    /// between `= <` and the literal's opening brace/bracket, two
    /// arguments making a map and one a set (`{`) or list (`[`); anything
    /// else — `void`/`dynamic` spellings, function-typed arguments —
    /// keeps the unknown face, the under-report direction. The literal
    /// must also end the declarator ([`Self::literal_ends_declarator`]):
    /// a selector or operator continuation (`<int>[1].first`,
    /// `<int>[1] as Object`) types a different expression, so the face
    /// stays unknown and the diagnosing pass's read-side initializer
    /// consult answers what it can spell.
    fn typed_literal_initializer_ty(&mut self, name_end: u32) -> Option<Ty> {
        let bytes = self.source.as_bytes();
        let mut i = name_end as usize;
        Self::skip_literal_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b'=') {
            return None;
        }
        i += 1;
        Self::skip_literal_ws(bytes, &mut i);
        // A `const` keyword may ride the literal (`= const <int>[]`).
        if bytes.get(i..i + 5) == Some("const".as_bytes())
            && bytes.get(i + 5).is_some_and(u8::is_ascii_whitespace)
        {
            i += 5;
            Self::skip_literal_ws(bytes, &mut i);
        }
        if bytes.get(i) != Some(&b'<') {
            return None;
        }
        let spellings = Self::parse_literal_spellings(bytes, &mut i)?;
        Self::skip_literal_ws(bytes, &mut i);
        let head = match (bytes.get(i)?, spellings.len()) {
            (b'{', 2) => "Map",
            (b'{', 1) => "Set",
            (b'[', 1) => "List",
            _ => return None,
        };
        if !Self::literal_ends_declarator(bytes, i) {
            return None;
        }
        let args: Vec<Ty> = spellings
            .into_iter()
            .map(|spelling| self.literal_spelling_ty(spelling))
            .collect();
        Some(
            self.type_args
                .named(self.strings.intern(head), false, &args),
        )
    }

    /// The face of an unannotated declarator whose initializer is an
    /// unnamed-constructor creation — `static final _re = RegExp(r'…');`
    /// declares `RegExp` (the creation's static type is the class itself).
    /// The same byte-scan posture as [`Self::typed_literal_initializer_ty`]:
    /// a single capitalized identifier (optionally after `const`/`new`)
    /// directly followed by a balanced argument group that ends the
    /// declarator (`;`/`,`). Explicit type arguments ride the head
    /// (`final o = Obs<N>();` declares `Obs<N>`). Named constructors and
    /// static calls (`Foo.parse(…)` may return anything), inferred type
    /// arguments, and every other shape keep the unknown face. A head the
    /// scope resolves to a non-class or a generic class is filtered at the
    /// use site ([`Engine::typed_local`]'s consumers treat an unprovable
    /// head as silent).
    fn creation_initializer_ty(&mut self, name_end: u32) -> Option<Ty> {
        let bytes = self.source.as_bytes();
        let mut i = name_end as usize;
        Self::skip_literal_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b'=') || bytes.get(i + 1) == Some(&b'=') {
            return None;
        }
        i += 1;
        Self::skip_literal_ws(bytes, &mut i);
        for keyword in ["const", "new"] {
            if bytes.get(i..i + keyword.len()) == Some(keyword.as_bytes())
                && bytes
                    .get(i + keyword.len())
                    .is_some_and(u8::is_ascii_whitespace)
            {
                i += keyword.len();
                Self::skip_literal_ws(bytes, &mut i);
                break;
            }
        }
        let start = i;
        // A class-like head: capitalized, optionally behind the `$`
        // marker (`$Observable`).
        let lead = usize::from(bytes.get(start) == Some(&b'$'));
        if !bytes.get(start + lead).is_some_and(u8::is_ascii_uppercase) {
            return None;
        }
        while bytes
            .get(i)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
        {
            i += 1;
        }
        let head = std::str::from_utf8(&bytes[start..i]).ok()?;
        // Explicit type arguments (`Obs<N>()`) are the creation's own
        // instantiation: the static type is `Obs<N>` verbatim.
        let explicit = if bytes.get(i) == Some(&b'<') {
            Some(Self::parse_literal_spellings(bytes, &mut i)?)
        } else {
            None
        };
        if bytes.get(i) != Some(&b'(') {
            return None;
        }
        // The argument group: bracket-balanced, string contents skipped.
        let mut depth = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                }
                b'\'' | b'"' => {
                    let quote = bytes[i];
                    i += 1;
                    while i < bytes.len() && bytes[i] != quote {
                        i += if bytes[i] == b'\\' { 2 } else { 1 };
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if depth != 0 {
            return None;
        }
        Self::skip_literal_ws(bytes, &mut i);
        if !matches!(bytes.get(i), Some(b';' | b',')) {
            return None;
        }
        let head = self.strings.intern(head);
        Some(match explicit {
            Some(spellings) => {
                let args: Vec<Ty> = spellings
                    .into_iter()
                    .map(|spelling| self.literal_spelling_ty(spelling))
                    .collect();
                self.type_args.named(head, false, &args)
            }
            None => Ty::named(head),
        })
    }

    fn skip_literal_ws(bytes: &[u8], i: &mut usize) {
        while *i < bytes.len() && bytes[*i].is_ascii_whitespace() {
            *i += 1;
        }
    }

    /// Whether the collection literal whose opening bracket sits at
    /// `open` ends its declarator: after the bracket-balanced close (the
    /// same string-skipping posture [`Self::creation_initializer_ty`]
    /// runs over its argument group) the next code is `;`, `,`, or the
    /// cascade `..` — whose static type is its target's, the literal's
    /// own. A selector or operator continuation (`.first`, `as`, `+`)
    /// types a different expression and answers `false`, the gate
    /// [`Self::typed_literal_initializer_ty`] reads. An unbalanced group
    /// (a parse error upstream) answers `false` too, the under-report
    /// direction.
    fn literal_ends_declarator(bytes: &[u8], open: usize) -> bool {
        let mut depth = 0usize;
        let mut close = None;
        let mut i = open;
        while i < bytes.len() {
            match bytes[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth = match depth.checked_sub(1) {
                        Some(depth) => depth,
                        None => return false,
                    };
                    if depth == 0 {
                        close = Some(i);
                        break;
                    }
                }
                b'\'' | b'"' => {
                    let quote = bytes[i];
                    i += 1;
                    while i < bytes.len() && bytes[i] != quote {
                        i += if bytes[i] == b'\\' { 2 } else { 1 };
                    }
                }
                _ => {}
            }
            i += 1;
        }
        let Some(close) = close else {
            return false;
        };
        i = close + 1;
        Self::skip_literal_ws(bytes, &mut i);
        match bytes.get(i) {
            Some(b';' | b',') => true,
            Some(b'.') => bytes.get(i + 1) == Some(&b'.'),
            _ => false,
        }
    }

    /// The const-creation face of the top-level declarator whose name ends
    /// at `name_end`: the initializer must be exactly one bare creation
    /// `C(name: value, ...)` — a single capitalized head, no explicit type
    /// arguments, no selector, every argument named, and the call the
    /// whole initializer (`,`/`;` right after the closing paren; a `new`
    /// head never captures — that initializer is not constant). Any other
    /// shape captures no face and the use site defers. Byte-level walk
    /// beside [`Builder::creation_initializer_ty`], bounded by the
    /// initializer's own extent.
    fn const_creation_face(&mut self, name_end: u32) -> Option<ConstCreationFace> {
        let bytes = self.source.as_bytes();
        let mut i = name_end as usize;
        Self::skip_literal_ws(bytes, &mut i);
        if bytes.get(i) != Some(&b'=') || bytes.get(i + 1) == Some(&b'=') {
            return None;
        }
        i += 1;
        Self::skip_literal_ws(bytes, &mut i);
        if bytes.get(i..i + 5) == Some(b"const")
            && bytes.get(i + 5).is_some_and(u8::is_ascii_whitespace)
        {
            i += 5;
            Self::skip_literal_ws(bytes, &mut i);
        }
        let head_start = i;
        let lead = usize::from(bytes.get(i) == Some(&b'$'));
        if !bytes.get(i + lead).is_some_and(u8::is_ascii_uppercase) {
            return None;
        }
        while bytes
            .get(i)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
        {
            i += 1;
        }
        let head = std::str::from_utf8(&bytes[head_start..i]).ok()?;
        if bytes.get(i) != Some(&b'(') {
            return None;
        }
        // The group's extent — bracket-balanced, string contents skipped
        // (the `creation_initializer_ty` walk).
        let group_open = i;
        let mut depth = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'(' | b'[' | b'{' => depth += 1,
                b')' | b']' | b'}' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        break;
                    }
                }
                b'\'' | b'"' => {
                    let quote = bytes[i];
                    i += 1;
                    while i < bytes.len() && bytes[i] != quote {
                        i += if bytes[i] == b'\\' { 2 } else { 1 };
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if depth != 0 || bytes.get(i) != Some(&b')') {
            return None;
        }
        let group_close = i;
        let mut after = group_close + 1;
        Self::skip_literal_ws(bytes, &mut after);
        if !matches!(bytes.get(after), Some(b';' | b',')) {
            return None;
        }
        // Split the group into top-level segments (a trailing comma leaves
        // one empty tail), then read each as `label: value`.
        let mut segments: Vec<(usize, usize)> = Vec::new();
        let mut at = group_open + 1;
        let mut start = at;
        let mut inner = 0usize;
        while at < group_close {
            match bytes[at] {
                b'(' | b'[' | b'{' => inner += 1,
                b')' | b']' | b'}' => inner = inner.checked_sub(1)?,
                b'\'' | b'"' => {
                    let quote = bytes[at];
                    at += 1;
                    while at < group_close && bytes[at] != quote {
                        at += if bytes[at] == b'\\' { 2 } else { 1 };
                    }
                }
                b',' if inner == 0 => {
                    segments.push((start, at));
                    start = at + 1;
                }
                _ => {}
            }
            at += 1;
        }
        segments.push((start, group_close));
        let mut named: Vec<(StringId, StringId)> = Vec::new();
        for (start, end) in segments {
            let mut at = start;
            Self::skip_literal_ws(bytes, &mut at);
            let label_start = at;
            if !bytes
                .get(at)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_' || *b == b'$')
            {
                // An empty segment (the trailing comma) or a positional
                // argument: only the empty tail is admissible.
                if bytes[label_start..end].iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                return None;
            }
            while bytes
                .get(at)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'$')
            {
                at += 1;
            }
            let label = std::str::from_utf8(&bytes[label_start..at]).ok()?;
            Self::skip_literal_ws(bytes, &mut at);
            if bytes.get(at) != Some(&b':') {
                return None;
            }
            at += 1;
            while at < end && bytes[at].is_ascii_whitespace() {
                at += 1;
            }
            let mut value_end = end;
            while value_end > at && bytes[value_end - 1].is_ascii_whitespace() {
                value_end -= 1;
            }
            if value_end <= at {
                return None;
            }
            let value = std::str::from_utf8(&bytes[at..value_end]).ok()?;
            named.push((self.strings.intern(label), self.strings.intern(value)));
        }
        Some(ConstCreationFace {
            container: self.strings.intern(head),
            named: named.into(),
        })
    }

    /// Parses `<t1, t2, ...>` (the opening `<` at `*i`) into its
    /// top-level spellings, leaving `*i` past the closing `>`.
    fn parse_literal_spellings(bytes: &[u8], i: &mut usize) -> Option<Vec<LiteralTypeSpelling>> {
        *i += 1;
        let mut spellings = Vec::new();
        loop {
            spellings.push(Self::parse_literal_spelling(bytes, i)?);
            Self::skip_literal_ws(bytes, i);
            match bytes.get(*i)? {
                b',' => *i += 1,
                b'>' => {
                    *i += 1;
                    return Some(spellings);
                }
                _ => return None,
            }
        }
    }

    /// One conservatively parsed type spelling: a dot-joined identifier
    /// head with optional type arguments and a trailing `?`. `None` on
    /// any byte the grammar does not accept, and on the spellings that
    /// are not named faces (`void`, `dynamic`).
    fn parse_literal_spelling(bytes: &[u8], i: &mut usize) -> Option<LiteralTypeSpelling> {
        Self::skip_literal_ws(bytes, i);
        let mut head = String::new();
        loop {
            let start = *i;
            if !bytes
                .get(start)
                .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            {
                return None;
            }
            let mut end = start;
            while bytes
                .get(end)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                end += 1;
            }
            if !head.is_empty() {
                head.push('.');
            }
            head.push_str(std::str::from_utf8(&bytes[start..end]).ok()?);
            *i = end;
            if bytes.get(*i) == Some(&b'.')
                && bytes
                    .get(*i + 1)
                    .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            {
                *i += 1;
            } else {
                break;
            }
        }
        if head == "void" || head == "dynamic" {
            return None;
        }
        let mut args = Vec::new();
        if bytes.get(*i) == Some(&b'<') {
            args = Self::parse_literal_spellings(bytes, i)?;
        }
        Self::skip_literal_ws(bytes, i);
        let nullable = if bytes.get(*i) == Some(&b'?') {
            *i += 1;
            true
        } else {
            false
        };
        Some(LiteralTypeSpelling {
            head,
            nullable,
            args,
        })
    }

    /// Interns one parsed spelling into a `Ty`: the head through the
    /// string table (dot-joined spellings intern whole), the argument
    /// list through the canonical pool.
    fn literal_spelling_ty(&mut self, spelling: LiteralTypeSpelling) -> Ty {
        let args: Vec<Ty> = spelling
            .args
            .into_iter()
            .map(|arg| self.literal_spelling_ty(arg))
            .collect();
        self.type_args.named(
            self.strings.intern(&spelling.head),
            spelling.nullable,
            &args,
        )
    }

    /// Latches the head identifier of the annotation being parsed (the
    /// star binds to whatever declaration follows, top-level or member —
    /// the claim points decide the face it lands on; the W7 constructor
    /// face rides the diagnoser's own annotation latch).
    fn note_annotation_head(&mut self, name: StringId, range: SourceRange) {
        self.open_annotation = Some(Annotation {
            name,
            range,
            args_text: None,
        });
    }

    /// Joins one qualified segment into the open annotation's name
    /// (`@meta.sealed` interns the dot-joined spelling once; the string
    /// table dedups repeated spellings).
    fn note_annotation_segment(&mut self, name: StringId, range: SourceRange) {
        if let Some(open) = &mut self.open_annotation {
            let joined = format!(
                "{}.{}",
                self.strings.resolve(open.name),
                self.strings.resolve(name)
            );
            open.name = self.strings.intern(&joined);
            open.range.length = range.offset + range.length - open.range.offset;
        }
    }

    /// Seals the open annotation into the pending star, `@` through the
    /// name's last segment, folding the argument group's verbatim source
    /// text when one parsed (the signature face hashes it, so an
    /// argument-only edit flips the L2 gate). The parser fires
    /// `end_metadata` exactly once per `begin_metadata` (linear
    /// `parse_metadata`), so `take` sees the entry when one was captured
    /// and `None` for nameless junk.
    fn seal_annotation(&mut self, at_offset: u32, end: Token) {
        if let Some(mut open) = self.open_annotation.take() {
            open.args_text = self.annotation_args_text(end);
            open.range.length += open.range.offset - at_offset;
            open.range.offset = at_offset;
            self.pending_annotations.push(open);
        }
    }

    /// The interned `(...)` source text of the sealed annotation's
    /// argument group, `None` when the metadata ended without a scanned,
    /// balanced group: no arguments (the parser fired `handle_no_arguments`
    /// and `end` is the unconsumed follower), or recovery-degenerate shapes
    /// (synthetic closers are not in the token table) — the argument-less
    /// direction.
    fn annotation_args_text(&self, end: Token) -> Option<StringId> {
        let close = self.tokens.get(end.id as usize)?;
        if close.kind != TokenKind::CloseParen {
            return None;
        }
        let mut depth = 0u32;
        let mut index = end.id;
        let open = loop {
            let token = self.tokens.get(index as usize)?;
            match token.kind {
                TokenKind::CloseParen => depth += 1,
                TokenKind::OpenParen => {
                    depth -= 1;
                    if depth == 0 {
                        break token;
                    }
                }
                _ => {}
            }
            index = index.checked_sub(1)?;
        };
        Some(
            self.strings
                .intern(&self.source[open.byte_range().start..close.byte_range().end]),
        )
    }

    /// The interned source text from `start`'s beginning through `end`'s
    /// beginning — the default-value slice (`= 3`'s expression as written;
    /// trailing spacing inside the slice is part of the face, the
    /// conservative direction). `None` when either boundary is not in the
    /// token table (a synthetic recovery token carries no honest span) or
    /// recovery inverted the order — a malformed slice must answer
    /// argument-less, never panic the capture.
    fn intern_span_text(&self, start: Token, end: Token) -> Option<StringId> {
        let from = self.tokens.get(start.id as usize)?.byte_range().start;
        let to = self.tokens.get(end.id as usize)?.byte_range().start;
        (from <= to).then(|| self.strings.intern(&self.source[from..to]))
    }

    /// Drops the pending star: a declaration boundary that claims no
    /// annotations (directives, top-level executables, typedefs, member
    /// ends — anything whose star binds to nothing) discards what pended
    /// before it.
    fn drop_pending_annotations(&mut self) {
        self.pending_annotations.clear();
    }

    /// Closes the open annotation capture at the completing head: the
    /// re-fired parameterized head merges into the root (carrying the
    /// trailing `?`), and a single-root site arms the tree beside the
    /// declared type. A completion inside an open argument group (the
    /// inner `T` of `List<T>`) routes into the site and leaves it open —
    /// the site is only claimed when its outermost group has closed. Any
    /// other shape — a leftover root, an ambiguous multi-root site —
    /// drops the capture: the argument-less direction.
    fn complete_type_site(
        &mut self,
        head: StringId,
        nullable: bool,
        range: SourceRange,
    ) -> Option<TypeTree> {
        let mut site = self.capture.take()?;
        site.leaf(head, nullable, range);
        if !site.stack.is_empty() {
            self.capture = Some(site);
            return None;
        }
        let mut roots = site.done;
        if roots.len() == 1 { roots.pop() } else { None }
    }

    fn open_container(
        &mut self,
        kind: ContainerKind,
        name: Option<(StringId, SourceRange)>,
        tag: MicroKind,
    ) {
        if let Some((name, range)) = name {
            let _ = self.declare_top(name, range, TopDecl::bare(tag), container_tier(kind));
        }
        // The declaration's metadata star closed before this open (the
        // parser fires it first); it belongs to this container.
        let annotations = std::mem::take(&mut self.pending_annotations);
        // The header's type variables closed before this open (official
        // event order); they belong to this container.
        let header_type_params = std::mem::take(&mut self.header_type_params);
        // Class, enum, and mixin headers carry supertype clauses; the
        // window ends at the header-closing event (`handle_class_header` /
        // `handle_enum_header` / `handle_mixin_header`). A named mixin
        // application fires none of those — its buffer commits at the
        // declaration's end instead. Extension headers carry no subtype
        // edges; an extension type's `implements`/`with` names ARE clause
        // faces (its instance-member interface — the representation type
        // itself is not one and stays out through the `formal_depth` gate
        // in `note_header_reference`).
        self.in_class_header = matches!(
            kind,
            ContainerKind::Class
                | ContainerKind::Enum
                | ContainerKind::Mixin
                | ContainerKind::ExtensionType
        );
        self.header_interfaces.clear();
        self.header_trees.clear();
        self.header_residue.clear();
        // The extension on-type latch and the extension-type rep-formal
        // capture open with the container and close at the body events.
        self.header_capture_open = matches!(
            kind,
            ContainerKind::Extension | ContainerKind::ExtensionType
        );
        self.extension_on_type = None;
        self.extension_on_type_nullable = false;
        self.extension_on_ty = None;
        // The header's type-variable spellings — every container kind's
        // receiver-instantiation pairing reads them in declaration order
        // (a member face's container parameters substitute against the
        // receiver's written arguments zipped onto THIS list), and an
        // extension's application face additionally treats an `on`
        // argument naming one as instantiable against the receiver. The
        // header's type variables closed before this open (official event
        // order), so the still-buffered `type_var_group` is the
        // container's list — but only when the header actually parsed one:
        // `header_type_params` carries a count only from a real group,
        // which also keys the take (a parameterless `extension E` after
        // `class C<T>` must not inherit C's still-buffered names).
        let type_param_names = if header_type_params > 0 {
            std::mem::take(&mut self.type_var_group)
        } else {
            Vec::new()
        };
        // The bounds ride the same window (their buffer mutated in lockstep
        // with the names); an absent bound stays at its `Dynamic`
        // placeholder. Every container kind keeps them: a class's bounds
        // instantiate its raw receivers, an extension's gate its `on` face.
        let type_param_bounds = if header_type_params > 0 {
            std::mem::take(&mut self.type_var_bounds)
        } else {
            Vec::new()
        };
        // The variance modifiers ride the same window and the same take
        // gate: only class/enum/mixin headers accept them (the parser's
        // `allowsVariance` face), and a parameterless header must not
        // inherit a previous declaration's still-buffered modifiers — the
        // same hazard the names' gate closes.
        let type_param_variances = if header_type_params > 0 {
            std::mem::take(&mut self.type_var_variances)
        } else {
            Vec::new()
        };
        // The member-claim scope: an `augment` declaration joins its
        // element's introduction (upstream keys the context on the merged
        // element's first fragment), every other declaration opens a fresh
        // pair — two same-named introductions are two elements with two
        // scopes. An unnamed extension never matches (its symbol is
        // `StringId::NONE`).
        let scope = if self.declaring_augment {
            name.and_then(|(name, _)| {
                self.member_scopes
                    .iter()
                    .position(|scope| scope.name == name)
            })
        } else {
            None
        }
        .unwrap_or_else(|| {
            self.member_scopes.push(MemberScope {
                name: name.map_or(StringId::NONE, |(name, _)| name),
                instance: NameMapBuilder::default(),
                statics: NameMapBuilder::default(),
            });
            self.member_scopes.len() - 1
        });
        self.containers.push(OpenContainer {
            name,
            kind,
            superclass: None,
            is_abstract: false,
            is_base: false,
            is_final: false,
            is_interface: false,
            is_mixin_class: false,
            is_mixin_application: false,
            members: NameMapBuilder::default(),
            scope,
            type_params: header_type_params,
            type_param_names,
            type_param_bounds,
            type_param_variances,
            sealed: false,
            with_clause: Vec::new(),
            implements_clause: Vec::new(),
            on_clause: Vec::new(),
            with_clause_args: Vec::new(),
            implements_clause_args: Vec::new(),
            on_clause_args: Vec::new(),
            superclass_args: ArgListId::EMPTY,
            header_residue: Vec::new(),
            primary_formals: Vec::new(),
            enum_constants: Vec::new(),
            ctor_named: Vec::new(),
            ctor_has_unnamed: false,
            ctor_declared: 0,
            ctor_const: false,
            ctor_formals: NameMapBuilder::default(),
            factory_formals: NameMapBuilder::default(),
            annotations,
            augment_kw: None,
            augment_modifiers: AugmentModifiers::default(),
            augment_type_params: Vec::new(),
            augment_extends: None,
        });
        // The `extends` head latches on class-family declarations only
        // (including a named mixin application's head type); enum
        // `with`/`implements` and mixin `on`/`implements` names are plain
        // supertype edges and buffer into the interface set.
        self.header_super_open = matches!(kind, ContainerKind::Class);
        self.super_candidate = None;
    }

    fn close_container(&mut self) {
        self.header_super_open = false;
        self.super_candidate = None;
        self.in_class_header = false;
        self.header_capture_open = false;
        self.header_interfaces.clear();
        self.header_trees.clear();
        self.declaring_augment = false;
        // A trailing star (recovery residue after the last member) binds to
        // nothing once the body closed — drop it before it could leak into
        // the next container's own star.
        self.drop_pending_annotations();
        self.field_annotations.clear();
        let extension_on_type = self.extension_on_type.take();
        let extension_on_ty = self.extension_on_ty.take().unwrap_or(Ty::Unknown);
        let Some(mut open) = self.containers.pop() else {
            return;
        };
        if let Some(augment_kw) = open.augment_kw {
            // The augmentation declaration's own capture: the kind word and
            // the header face the verifier compares against the target.
            let kind = match open.kind {
                ContainerKind::Class => AugKind::Class,
                ContainerKind::Mixin => AugKind::Mixin,
                ContainerKind::Enum => AugKind::Enum,
                ContainerKind::Extension => AugKind::Extension,
                ContainerKind::ExtensionType => AugKind::ExtensionType,
            };
            let type_params = std::mem::take(&mut open.augment_type_params);
            let (name, name_range) = open.name.unwrap_or((
                self.strings.intern(""),
                SourceRange {
                    offset: 0,
                    length: 0,
                },
            ));
            self.augmentations.push(AugmentDecl {
                kind,
                name,
                display_name: name,
                name_range,
                augment_kw,
                container: None,
                is_static: false,
                is_final: false,
                modifiers: open.augment_modifiers,
                extends_kw: open.augment_extends,
                type_params: type_params.into_boxed_slice(),
                type_params_close: self.type_group_close,
                return_ty: None,
                return_ty_range: None,
                formals: Box::new([]),
                parens: None,
                group_open: None,
                const_kw: None,
                factory_kw: None,
                // A container augmentation carries no executable body.
                is_complete: false,
            });
        }
        let members = open.members;
        let type_param_names = std::mem::take(&mut open.type_param_names).into_boxed_slice();
        let type_param_bounds = std::mem::take(&mut open.type_param_bounds).into_boxed_slice();
        // Sealed with the other two columns. The extension faces take their
        // own copies of the names/bounds above; no extension declaration
        // accepts a variance modifier (the parser's `allowsVariance` face),
        // so the modifier column stays the container row's own fact.
        let type_param_variances =
            std::mem::take(&mut open.type_param_variances).into_boxed_slice();
        if open.kind == ContainerKind::Extension && open.name.is_none() {
            // An unnamed extension has no container entry: its application
            // face owns the members outright. An on-type that never produced
            // an honest name stays `None` — the face can never apply, so its
            // members only ever suppress (under-report, never
            // false-positive).
            self.extension_faces.push(ExtensionFace {
                name: None,
                on_type: extension_on_type,
                on_type_nullable: self.extension_on_type_nullable,
                on_ty: extension_on_ty,
                type_param_names,
                type_param_bounds,
                members: members.finish(),
                // The unnamed face keeps the same star the container open
                // claimed — the application-use reporter answers the
                // extension's tag off the face itself.
                annotations: open.annotations.clone().into_boxed_slice(),
            });
            return;
        }
        if open.kind == ContainerKind::Extension {
            // A named extension is both an application face and a
            // named container; the two hold the same member set (and the
            // same type-parameter spellings — the container's own pairing
            // keeps its boxed copy).
            self.extension_faces.push(ExtensionFace {
                name: open.name.map(|(name, _)| name),
                on_type: extension_on_type,
                on_type_nullable: self.extension_on_type_nullable,
                on_ty: extension_on_ty,
                type_param_names: type_param_names.clone(),
                type_param_bounds: type_param_bounds.clone(),
                members: members.clone().finish(),
                // The same star the container row seals below — the face's
                // own copy so the use reporter never joins the container.
                annotations: open.annotations.clone().into_boxed_slice(),
            });
        }
        if let Some((name, _range)) = open.name {
            self.container_order.push(name);
            // The unnamed face: an unnamed constructor was declared, or
            // none was at all — the implicit default stands (a named-only
            // declaration kills it). Read before `ctor_named` moves into
            // `constructors`.
            let has_unnamed_constructor =
                open.ctor_has_unnamed || (open.ctor_named.is_empty() && open.ctor_declared == 0);
            let ctor_facts = CtorFacts {
                declared: open.ctor_declared,
                explicit_unnamed: open.ctor_has_unnamed,
            };
            let closed = Container {
                kind: open.kind,
                is_abstract: open.is_abstract,
                is_base: open.is_base,
                is_final: open.is_final,
                is_interface: open.is_interface,
                is_mixin_class: open.is_mixin_class,
                is_mixin_application: open.is_mixin_application,
                superclass: open.superclass,
                // The claiming fragment's own `extends` fact — the merged
                // edge above takes a same-unit augment's clause on the fold,
                // while this flag keeps the per-fragment answer
                // (`firstFragment.hasExtendsClause`).
                intro_superclass: open.superclass.is_some(),
                members: members.finish(),
                type_params: open.type_params,
                type_param_names,
                type_param_bounds,
                type_param_variances,
                sealed: open.sealed,
                // The clause columns seal at exact length here — the
                // push-grown staging Vecs shed their growth slack by
                // construction, and the finished container never grows.
                with_clause: open.with_clause.into_boxed_slice(),
                implements_clause: open.implements_clause.into_boxed_slice(),
                on_clause: open.on_clause.into_boxed_slice(),
                with_clause_args: open.with_clause_args.into_boxed_slice(),
                implements_clause_args: open.implements_clause_args.into_boxed_slice(),
                on_clause_args: open.on_clause_args.into_boxed_slice(),
                superclass_args: open.superclass_args,
                header_residue: open.header_residue.into_boxed_slice(),
                primary_formals: open.primary_formals.into_boxed_slice(),
                enum_constants: open.enum_constants.into_boxed_slice(),
                constructors: open.ctor_named.into_boxed_slice(),
                has_unnamed_constructor,
                has_const_constructor: open.ctor_const,
                ctor_formals: open.ctor_formals.finish(),
                factory_formals: open.factory_formals.finish(),
                annotations: open.annotations.into_boxed_slice(),
            };
            let sitting_kind = self.named_containers.get(&name).map(|sitting| sitting.kind);
            // An `augment` head is a FRAGMENT of the element its
            // introduction declares (`fragment.element.firstFragment`,
            // upstream Dart SDK source, `pkg/analyzer/lib/src/dart/element/
            // element.dart`: an element's members, enum constants and
            // constructors are the union over its fragments), so a fragment
            // closing onto a row this unit already claimed FOLDS into that
            // row instead of living on a face of its own. One element, one
            // face: member lookup, the override and unused faces, and the
            // library-wide fragment merge (`library::ElementFragments`) all
            // read the union without a per-consumer patch.
            //
            // A fragment whose kind differs from the row it names augments
            // no such element (`augmentation_of_different_declaration_kind`),
            // so it folds into nothing and claims nothing.
            if open.augment_kw.is_some() && sitting_kind == Some(open.kind) {
                self.fold_fragment(name, &closed, ctor_facts);
                return;
            }
            // Keep-first within a tier — and an `augment` head NEVER
            // claims: the element's own row is its introduction's face, so
            // a later `augment` of the same name never displaces it, and a
            // row it opened itself (no introduction in this unit) is the
            // fragment face the library-wide merge reads
            // (`library::ElementFragments`).
            //
            // Two INTRODUCTIONS of one name are two upstream elements, and
            // the name resolves to the earlier claim tier
            // (`LibraryDeclarations` adds enums → extensions → extension
            // types → mixins → classes, `_getters[id] ??=`, scope.dart
            // :317-326/:880-885) — `class C {} mixin C {}` resolves `C` to
            // the MIXIN element, so the earlier-tier introduction's row
            // displaces the sitting face just like `decls` does in
            // [`Builder::declare_top`]. Keeping the containers claim on the
            // same rule is also what makes `existing_tier`'s
            // extension-type probe honest: the row under a colliding name
            // is always the claim winner's, never a displaced loser's.
            let claims = match sitting_kind {
                Some(kind) => {
                    open.augment_kw.is_none() && container_tier(open.kind) < container_tier(kind)
                }
                // A vacant slot inserts whatever closed — an `augment`
                // keeps the keep-first write too: its own row is the
                // fragment face the element merge reads.
                None => true,
            };
            if claims {
                self.named_containers.insert(name, closed);
                self.element_ctors.insert(name, ctor_facts);
            }
        }
        // The member-claim scope rows stay in `member_scopes` past this
        // close: the oracle's scopes live on the merged element (its first
        // fragment), so a later `augment` of this declaration opens onto
        // the same pair (`member_dup_claim`'s note). Extension headers
        // capture no residue (their window's types latch through
        // `note_header_reference`, not the clause buffer), so nothing else
        // to commit here.
    }

    /// Folds `fragment` — an `augment` head's just-closed face — into the
    /// element row this unit already claimed for `name`
    /// (`close_container`'s fragment arm; the caller proved the row exists
    /// and that the kinds match).
    ///
    /// The columns an augmentation can grow take the fragment's
    /// declarations; the ones the introduction owns alone (kind, modifiers,
    /// type parameters, metadata) keep the element's. A spelling the element
    /// already has keeps ITS row — the repeat is `duplicate_definition`'s
    /// business (`member_dup_claim`), and the library-wide fragment merge
    /// applies the same keep-first rule (`library::ElementFragments`).
    ///
    /// A member carrying its OWN `augment` modifier folds nowhere: it is an
    /// augmentation fragment of the member element, not an introduction in
    /// this container, so the merged member map (the introduction face every
    /// member-shaped consumer reads) must not absorb it — upstream keeps the
    /// fragment identity on the member's own chain
    /// (`fragment.isAugmentation`, `element_builder.dart`:
    /// `fragment.isAugmentation = node.augmentKeyword != null`), and the
    /// augmentation verifier walks that chain, never the merged map. A
    /// member WITHOUT the modifier folds as before — it is an introduction
    /// the fragment makes into the element.
    fn fold_fragment(&mut self, name: StringId, fragment: &Container, fragment_ctors: CtorFacts) {
        let Some(mut sitting) = self.named_containers.get(&name).cloned() else {
            return;
        };
        // The `augment`-marked members fold nowhere — except enum
        // constants: the `constant_variable_augmentation` check walks the
        // merged container's constants and reads the constant's own
        // `augment` keyword (upstream fires it per constant FRAGMENT,
        // `visitEnumConstantDeclaration`, error_verifier.dart:808-818), so
        // the fragment identity has to survive the fold. A colliding
        // constant keeps the introduction's row payload (its annotations
        // and declared type are the element's) but takes the fragment's
        // `is_augment` and name span — the check's anchor is the
        // augmenting name token.
        let augment_constants: Vec<(StringId, MemberEntry)> =
            if fragment.kind == ContainerKind::Enum {
                fragment
                    .enum_constants
                    .iter()
                    .filter_map(|constant| {
                        let entry = fragment.members.get(constant)?;
                        if !entry.is_augment {
                            return None;
                        }
                        let merged = match sitting.members.get(constant) {
                            Some(intro) => MemberEntry {
                                is_augment: true,
                                name_range: entry.name_range,
                                ..intro.clone()
                            },
                            None => entry.clone(),
                        };
                        Some((*constant, merged))
                    })
                    .collect()
            } else {
                Vec::new()
            };
        sitting.members = augment_constants
            .iter()
            .cloned()
            .chain(sitting.members.iter().cloned())
            .chain(
                fragment
                    .members
                    .iter()
                    .filter(|(_, entry)| !entry.is_augment)
                    .cloned(),
            )
            .collect();
        // Declaration order: the element's constants first, then every
        // fragment's (upstream `EnumElementImpl.constants` is the merged
        // field list filtered by `isEnumConstant`). A repeated spelling is a
        // duplicate the member claim already reported — the witness list
        // keeps one.
        sitting.enum_constants = union(&sitting.enum_constants, &fragment.enum_constants);
        sitting.constructors = union(&sitting.constructors, &fragment.constructors);
        sitting.ctor_formals = sitting
            .ctor_formals
            .iter()
            .chain(fragment.ctor_formals.iter())
            .cloned()
            .collect();
        sitting.factory_formals = sitting
            .factory_formals
            .iter()
            .chain(fragment.factory_formals.iter())
            .cloned()
            .collect();
        sitting.has_const_constructor |= fragment.has_const_constructor;
        // `extends` is one edge: the introduction's superclass stands, a
        // fragment's fills the gap. `with`/`implements`/`on` are lists the
        // fragment adds to (`augment class C with M {}` makes `C().m()`
        // resolve). The written-args columns merge under the same rules —
        // an edge the fragment fills carries the fragment's head arguments,
        // and a clause face's first mention keeps its args.
        if sitting.superclass.is_none() {
            sitting.superclass = fragment.superclass;
            sitting.superclass_args = fragment.superclass_args;
        }
        let (names, args) = union_args(
            &sitting.with_clause,
            &sitting.with_clause_args,
            &fragment.with_clause,
            &fragment.with_clause_args,
        );
        sitting.with_clause = names;
        sitting.with_clause_args = args;
        let (names, args) = union_args(
            &sitting.implements_clause,
            &sitting.implements_clause_args,
            &fragment.implements_clause,
            &fragment.implements_clause_args,
        );
        sitting.implements_clause = names;
        sitting.implements_clause_args = args;
        let (names, args) = union_args(
            &sitting.on_clause,
            &sitting.on_clause_args,
            &fragment.on_clause,
            &fragment.on_clause_args,
        );
        sitting.on_clause = names;
        sitting.on_clause_args = args;
        // The implicit default's gate is the ELEMENT's declaration count, so
        // the fragment's declarations join the element's before the flag is
        // re-derived (`class C {} augment class C {C.named();}` has no
        // `C()`; `class C {C();} augment class C {C.named();}` keeps it).
        let facts = self.element_ctors.entry(name).or_default();
        facts.declared += fragment_ctors.declared;
        facts.explicit_unnamed |= fragment_ctors.explicit_unnamed;
        sitting.has_unnamed_constructor = facts.explicit_unnamed || facts.declared == 0;
        self.named_containers.insert(name, sitting);
    }

    /// Marks the open container `sealed` (the `sealed` modifier event).
    fn mark_sealed(&mut self) {
        if let Some(open) = self.containers.last_mut() {
            open.sealed = true;
        }
    }

    /// Marks the open container `abstract` (the class header's `abstract`
    /// modifier; class-family declarations only).
    fn mark_abstract(&mut self) {
        if let Some(open) = self.containers.last_mut() {
            open.is_abstract = true;
        }
    }

    /// Marks one of the open container's declared class-modifier facts (the
    /// header keyword events: `base`/`final`/`interface` and the `mixin
    /// class` form).
    fn mark_modifier(&mut self, set: impl FnOnce(&mut OpenContainer)) {
        if let Some(open) = self.containers.last_mut() {
            set(open);
        }
    }

    /// Ends the declaration-header window (`handle_class_header` /
    /// `handle_enum_header` / `handle_mixin_header`): every still-buffered
    /// name is unattributed residue. The clause events normally drain the
    /// window first, so what reaches here is recovery residue — plus a named
    /// mixin application's `implements` names until the parser lands their
    /// real `handle_implements(Some, count)` emission (ticket #460; until
    /// then that form's interface edges under-report, never false-positive).
    fn end_header_window(&mut self) {
        self.in_class_header = false;
        self.header_trees.clear();
        let buffered = std::mem::take(&mut self.header_interfaces);
        let residue = &mut self.header_residue;
        if let Some(open) = self.containers.last_mut() {
            open.header_residue
                .extend(buffered.into_iter().map(|(name, _)| name));
        } else {
            residue.extend(buffered.into_iter().map(|(name, _)| name));
        }
    }

    /// Latches the open extension's `on` clause type into
    /// [`Builder::extension_on_ty`], arguments included: the on-type is
    /// always the last completed type of an extension header, so the
    /// still-armed pair at the header's close is it. A body event for any
    /// other container kind leaves the armed pair alone — it belongs to
    /// that declaration's own consumers. A header that never produced an
    /// honest type leaves `None` (the face's head-level `on_type` gate
    /// already keeps it out).
    fn latch_extension_on_ty(&mut self) {
        if !self.header_capture_open
            || self
                .containers
                .last()
                .is_none_or(|open| open.kind != ContainerKind::Extension)
        {
            return;
        }
        self.extension_on_ty = Some(self.take_armed());
    }

    /// Splits the buffered window at a clause boundary: the claimed names go
    /// to the open container's `which` clause list, the unclaimed ones to
    /// its residue. Each claimed name pairs with the buffered tree whose
    /// span covers its head identifier — the tree's written type arguments
    /// intern into the clause's parallel args column (one entry per name,
    /// `ArgListId::EMPTY` for an argument-less face or a dropped capture);
    /// unpaired trees drop with their residue names, the same
    /// unattributed-window posture the names keep.
    fn commit_header_clause(&mut self, which: HeaderClause, claim: ClauseClaim) {
        let buffered = std::mem::take(&mut self.header_interfaces);
        let (claimed, residue) = match claim {
            ClauseClaim::Keyword(offset) => {
                let at = buffered.partition_point(|(_, at)| *at <= offset);
                (buffered[at..].to_vec(), buffered[..at].to_vec())
            }
            ClauseClaim::Trailing(count) => {
                let at = buffered.len().saturating_sub(count);
                (buffered[at..].to_vec(), buffered[..at].to_vec())
            }
        };
        let mut trees = std::mem::take(&mut self.header_trees);
        let mut args: Vec<ArgListId> = Vec::with_capacity(claimed.len());
        for &(_, offset) in &claimed {
            // A face's annotation spans its head identifier (a qualified
            // `p.M<V>` anchors at the prefix token and still covers the
            // continuation), so containment pairs name and tree exactly;
            // each tree is claimed once.
            let tree = trees
                .iter()
                .position(|tree| tree.range.offset <= offset && offset < tree.range.end())
                .map(|at| trees.remove(at));
            args.push(tree.map_or(ArgListId::EMPTY, |tree| self.clause_tree_args(tree)));
        }
        self.header_trees = trees;
        // The `on` arm's element-side filter must run before the container
        // borrow below (upstream's `_toInterfaceTypeList` arm — see
        // [`Self::on_entry_is_interface`]).
        let on_keeps: Option<Vec<bool>> = (which == HeaderClause::On).then(|| {
            claimed
                .iter()
                .map(|&(name, _)| self.on_entry_is_interface(name))
                .collect()
        });
        if let Some(open) = self.containers.last_mut() {
            match which {
                HeaderClause::With => {
                    open.with_clause.extend(claimed.iter().map(|&(n, _)| n));
                    open.with_clause_args.extend(args);
                }
                HeaderClause::Implements => {
                    open.implements_clause
                        .extend(claimed.iter().map(|&(n, _)| n));
                    open.implements_clause_args.extend(args);
                }
                HeaderClause::On => {
                    // Upstream's element-side filter
                    // (`_toInterfaceTypeList`, upstream Dart SDK source,
                    // types_builder.dart:47-53): an `on` head whose resolved
                    // type is not an `InterfaceType` never enters
                    // `superclassConstraints`. The name-level arm here chases
                    // the unit's own typedef decls — a terminal
                    // `Ty::Named` is a container (kept), every other
                    // terminal shape (a record expansion like
                    // `typedef Rec = (int i, String s)`, a function type)
                    // drops with its args. An unproven name keeps its slot:
                    // a cross-unit alias the unit table cannot see is the
                    // consumer's verdict, never a capture-time guess.
                    let keeps = on_keeps.unwrap_or_default();
                    for (((name, _), arg), keep) in claimed.iter().zip(args.iter()).zip(keeps) {
                        if keep {
                            open.on_clause.push(*name);
                            open.on_clause_args.push(*arg);
                        }
                    }
                }
            }
            open.header_residue
                .extend(residue.into_iter().map(|(n, _)| n));
        }
    }

    /// Whether an `on`-clause head can name an interface type at the
    /// element's grade (`_toInterfaceTypeList`'s `whereType<InterfaceType>`
    /// arm): chases the unit's own typedef decls through their right-hand
    /// `var_ty` — a `Ty::Named` terminal is a container name (kept); every
    /// other terminal (`Record`, `Function`, `Void`, …) is a non-interface
    /// type upstream drops from `superclassConstraints`. Anything unproven
    /// — a plain declaration, an alias whose right-hand side never
    /// captured, a name the unit table cannot see — keeps its slot (the
    /// under-drop direction: the consumer's own resolution verdict decides
    /// it, never a wrong drop at capture).
    fn on_entry_is_interface(&self, name: StringId) -> bool {
        let mut head = name;
        for _ in 0..8 {
            let Some(decl) = self.decls.get(&head) else {
                return true;
            };
            if decl.kind != MicroKind::TypeAlias {
                return true;
            }
            match decl.var_ty {
                Ty::Named { name: next, .. } => head = next,
                // An uncaptured right-hand side proves nothing — the
                // alias's terminal could still be a container the unit
                // table never saw.
                Ty::Unknown => return true,
                _ => return false,
            }
        }
        true
    }

    /// The written type arguments of one clause-face tree, interned: a
    /// poisoned or argument-less face stays [`ArgListId::EMPTY`] (the
    /// under-report direction — never wrong arguments).
    fn clause_tree_args(&mut self, tree: TypeTree) -> ArgListId {
        if tree.poisoned || tree.args.is_empty() {
            return ArgListId::EMPTY;
        }
        let args: Vec<Ty> = tree.args.into_iter().map(|arg| self.arg_ty(arg)).collect();
        self.type_args.intern(&args)
    }

    /// Buffers one header clause type name with its source offset
    /// (declarations.rs:1129-1172); the clause-boundary events later claim
    /// the names their event attributes and route the rest to residue.
    fn buffer_header_interface(&mut self, name: Option<StringId>, offset: u32) {
        if let Some(name) = name {
            self.header_interfaces.push((name, offset));
        }
    }

    /// Routes a class-header type reference: the type's name is the plain
    /// identifier or the continuation of a qualified `p.T` (the prefix
    /// token itself fires `PrefixedTypeReference`, which is not routed
    /// here). The extends head takes the still-open super slot (`extends
    /// p.S` keeps `S`); every later header name — a with/implements/on
    /// clause face, including a named mixin application's `with p.M` after
    /// the head latched — buffers toward the clause events. Inside an
    /// extension header window, the first plain reference latches the `on`
    /// type and the qualified continuation overwrites it (`on p.T` keeps
    /// `T`, the model's `p.S` convention). Identifiers inside a clause
    /// type's `<...>` argument list are argument positions and never route
    /// (the `type_arg_depth` gate).
    fn note_header_reference(
        &mut self,
        context: IdentifierContext,
        name: Option<StringId>,
        offset: u32,
    ) {
        // Argument-position identifiers (`List<int>`'s `int`, `Map<K, V>`'s
        // entries at any nesting depth) fire `TypeReference` like a clause
        // face, but they are parts of the enclosing type — never clause
        // entries and never an on-name. The parser delivers the groups as
        // balanced `begin_type_arguments`/`end_type_arguments` event pairs
        // (a merged `>>` closer splits one `>` per group), so the depth is
        // exact.
        if self.type_arg_depth > 0 {
            return;
        }
        // An extension type's representation formal parses its type inside
        // the primary-constructor `()` — `formal_depth` covers it, so the
        // rep type never lands in the clause buffer; only the `implements`/
        // `with` names after the group are clause entries.
        if self.formal_depth > 0 {
            return;
        }
        // The extension on-type latch (a container is always open here).
        if self.header_capture_open
            && self
                .containers
                .last()
                .is_some_and(|open| open.kind == ContainerKind::Extension)
        {
            match context {
                IdentifierContext::TypeReference => {
                    if self.extension_on_type.is_none() {
                        self.extension_on_type = name;
                    }
                }
                IdentifierContext::TypeReferenceContinuation => {
                    self.extension_on_type = name;
                }
                _ => {}
            }
            return;
        }
        // Record-field positions (`on (int i, String s)`): the names inside
        // a record-type annotation are field types, never clause faces —
        // the upstream recovery reports `expected_named_type` and the
        // element's clause list keeps no head at all
        // (`_toInterfaceTypeList`, types_builder.dart:47-53). The
        // extension arm already returned above, so only the class-family
        // buffer and the superclass latch gate here.
        if self.record_type_depth > 0 {
            return;
        }
        match context {
            IdentifierContext::TypeReference | IdentifierContext::TypeReferenceContinuation => {
                if self.header_super_open && self.super_candidate.is_none() {
                    self.super_candidate = name.map(|name| (name, offset));
                } else if self.in_class_header {
                    self.buffer_header_interface(name, offset);
                }
            }
            _ => {}
        }
    }

    /// Commits the buffered header type reference as the superclass edge
    /// (the `extends` clause or the named mixin application's head type),
    /// with the head's written type arguments (`extends S<int>` keeps
    /// `[int]`): the latched name pairs with the buffered tree whose span
    /// covers its identifier, the same containment rule the clause commits
    /// pair with.
    fn commit_super_candidate(&mut self) {
        let candidate = self.super_candidate.take();
        self.header_super_open = false;
        let Some((name, offset)) = candidate else {
            return;
        };
        let args = self
            .header_trees
            .iter()
            .position(|tree| tree.range.offset <= offset && offset < tree.range.end())
            .map_or(ArgListId::EMPTY, |at| {
                let tree = self.header_trees.remove(at);
                self.clause_tree_args(tree)
            });
        if let Some(open) = self.containers.last_mut()
            && open.superclass.is_none()
        {
            open.superclass = Some(name);
            open.superclass_args = args;
        }
    }

    /// Resolves a method's member name and kind from its get-or-set token.
    fn member_shape(&self, get_or_set: Option<Token>, name: StringId) -> (StringId, MemberKind) {
        let kw = get_or_set.and_then(|t| {
            self.tokens
                .get(t.id as usize)
                .map(|tok| &self.source[tok.byte_range()])
        });
        match kw {
            Some("get") => (name, MemberKind::Getter),
            Some("set") => (self.setter_spelling(name), MemberKind::Setter),
            _ => (name, MemberKind::Method),
        }
    }

    /// The member's arity-violation log entry, when the declaration's
    /// parameter shape is wrong (`error_verifier.dart:5688-5740` for the
    /// operator count table). Setters are absent by design: the parse tier
    /// owns that face outright (the `_ensureSetterFormalParameter` mirror,
    /// upstream Dart SDK source, `pkg/analyzer/lib/src/fasta/ast_builder.dart`
    /// :6464-6495 — the parser reports it at the setter name), and a second
    /// capture-time log row would double it in the merged report.
    fn member_arity_violation(
        &self,
        spelling: StringId,
        kind: MemberKind,
        formals: Option<&Formals>,
    ) -> Option<ArityViolation> {
        let found = formals.map_or(0_u16, |f| {
            u16::try_from(f.positional.len() + f.named.len()).unwrap_or(u16::MAX)
        });
        match kind {
            MemberKind::Method => {
                let text = self.strings.resolve(spelling);
                if text == "-" {
                    (found > 1).then_some(ArityViolation::OperatorMinus { found })
                } else if text == "[]=" {
                    (found != 2).then_some(ArityViolation::Operator {
                        name: spelling,
                        expected: 2,
                        found,
                    })
                } else if text == "~" {
                    (found != 0).then_some(ArityViolation::Operator {
                        name: spelling,
                        expected: 0,
                        found,
                    })
                } else if OPERATORS_WITH_ONE_PARAMETER.contains(&text) || text == "[]" {
                    (found != 1).then_some(ArityViolation::Operator {
                        name: spelling,
                        expected: 1,
                        found,
                    })
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// The dot-joined owner spelling the depth-1 formal belongs to — the
    /// `formal_annotations` side-map's key. A member `m` of container `C`
    /// keys under `C.m`; a top-level `f` under `f`; a constructor or
    /// factory under `C.<key>` where `<key>` is `ctor_formals`'s lookup
    /// spelling (the selector for `A.named`, the class name for the
    /// unnamed face — `pending_ctor_formals`'s key carries exactly that,
    /// already rewritten by `note_constructor_continuation`). `None` when
    /// no executable owns the formal (a function-type shape's nested list,
    /// or a name the collector cannot join — the tag-absent direction).
    fn formal_owner_key(&self) -> Option<StringId> {
        if let Some(pending) = &self.pending_member
            && let Some((member, _, _)) = pending.shape
            && let Some((container, _)) = self.containers.last().and_then(|open| open.name)
        {
            let joined = format!(
                "{}.{}",
                self.strings.resolve(container),
                self.strings.resolve(member)
            );
            return Some(self.strings.intern(&joined));
        }
        if let Some(pending) = &self.pending_top
            && let Some((name, _)) = pending.name
        {
            return Some(name);
        }
        if let Some((key, _)) = &self.pending_ctor_formals
            && let Some((container, _)) = self.containers.last().and_then(|open| open.name)
        {
            let joined = format!(
                "{}.{}",
                self.strings.resolve(container),
                self.strings.resolve(*key)
            );
            return Some(self.strings.intern(&joined));
        }
        if let Some(pending) = &self.pending_typedef
            && let Some((name, _)) = pending.name
        {
            // A typedef's own formal list (the old-style `typedef fx(x)`)
            // is the declaration's own group — the owner is the alias.
            return Some(name);
        }
        None
    }

    /// Attaches the depth-0 formal group to the pending executable, once.
    /// The constructor arm is first-wins like the member arm: a body
    /// closure's own group re-fires this at depth 0→1 after the header
    /// closed, and must not displace the constructor's table.
    fn attach_formals(&mut self) {
        let formals = Formals {
            positional: std::mem::take(&mut self.positional_formals).into_boxed_slice(),
            named: std::mem::take(&mut self.named_formals).into_boxed_slice(),
        };
        if let Some(pending) = &mut self.pending_member {
            if pending.formals.is_none() {
                pending.formals = Some(Box::new(formals));
            }
        } else if let Some(pending) = &mut self.pending_top
            && pending.formals.is_none()
        {
            pending.formals = Some(Box::new(formals));
        } else if let Some((_, slot)) = &mut self.pending_ctor_formals
            && slot.is_none()
        {
            *slot = Some(Box::new(formals));
        } else if let Some(pending) = &mut self.pending_typedef
            && pending.formals.is_none()
        {
            // An old-style alias's own group (`typedef fx(x, );` — the
            // depth-0 `FunctionTypeAlias` list): the columns of the
            // function type `end_typedef` synthesizes as the alias's
            // right-hand face.
            pending.formals = Some(Box::new(formals));
        }
    }

    /// Latches the depth-1 type-parameter count onto the pending declaration
    /// (method, top-level function, typedef, or innermost open container).
    /// Attaches the closed depth-1 count to the declaration it belongs to;
    /// `false` when nothing was open to receive it (a container header —
    /// [`Builder::open_container`] then consumes [`Builder::
    /// header_type_params`]). `group_end` is the group's closing offset: a
    /// group that closed BEFORE the declaration's own name rode its return
    /// type (`void Function<A>() m(int x)`) — the executable's
    /// genericity is only the group written after the name (`m<T>(...)`),
    /// and latching the return-type group would type a non-generic
    /// executable as generic (the tear-off freshening gate would then
    /// drop its face). An unrecoverable name keeps the attach (the
    /// pre-slot posture).
    fn attach_type_param_count(&mut self, group_end: u32) -> bool {
        if self.executable_header_done {
            return false;
        }
        let count = self.type_param_count;
        if let Some(pending) = &mut self.pending_member {
            // The group attaches only when it closes after the member's own
            // name — a depth-1 window that closed before the name is the
            // return type annotation's own group (`void Function<A>() m()`,
            // #2878): it belongs to the annotation's function shape, never
            // to the declaration.
            if pending
                .shape
                .as_ref()
                .is_some_and(|(_, _, range)| range.offset < group_end)
            {
                pending.type_params = count;
                pending.type_param_names = std::mem::take(&mut self.type_var_group);
                pending.type_param_bounds = std::mem::take(&mut self.type_var_bounds);
                // A member's own header cannot carry a variance modifier
                // (the parser's `allowsVariance` face is off for executable
                // headers), so the modifier buffer is drained with its
                // siblings and its content is the legacy default.
                self.type_var_variances.clear();
            }
        } else if let Some(pending) = &mut self.pending_top {
            // The same name-first rule (#2878): a generic top-level
            // function's group follows the name; a window closing before
            // the name (`Function<A>(List<int> x) f(int x)`) is the return
            // annotation's own group.
            if pending
                .name
                .as_ref()
                .is_some_and(|(_, range)| range.offset < group_end)
            {
                pending.type_params = count;
                // A generic top-level function's spellings ride the declaration
                // in declaration order — the cross-file closure-formal solver
                // pairs explicit type arguments against them positionally.
                pending.type_param_names = std::mem::take(&mut self.type_var_group);
                // The declared bounds ride beside their spellings: without
                // them the resolved bound ledger answers the unbounded face
                // for every use of the parameter (`T extends St` never
                // closes a switch, #3336).
                pending.type_param_bounds = std::mem::take(&mut self.type_var_bounds);
                // Same as the member face: an executable header carries no
                // variance modifier, so the buffer drains as all-legacy.
                self.type_var_variances.clear();
            }
        } else if let Some(pending) = &mut self.pending_typedef {
            // The declaring group closes before the right-hand side parses
            // (the parameters follow the name, the RHS follows `=`), so the
            // first depth-1 close seals the count — a function-type RHS
            // with its OWN `<...>` group (`typedef F22<T> = Function<A>(...)
            // Function(int x);`) closes a second depth-1 window whose count
            // must not overwrite the declaration's.
            if pending.type_params == 0 {
                pending.type_params = count;
            }
        } else if let Some(open) = self.containers.last_mut() {
            open.type_params = count;
        } else {
            return false;
        }
        true
    }

    /// The pending executable's arity log entries, drained at commit.
    fn drain_arity(
        &mut self,
        spelling: StringId,
        kind: MemberKind,
        range: SourceRange,
        formals: Option<&Formals>,
    ) {
        if let Some(violation) = self.member_arity_violation(spelling, kind, formals) {
            self.record_arity(violation, range);
        }
    }

    fn finish(mut self) -> FileElements {
        // A bailed parse can leave containers open; flush them so captured
        // members still surface (under-report bias).
        while !self.containers.is_empty() {
            self.close_container();
        }
        // The seal: every order/log column moves into a boxed slice at
        // exact length — a finished model is immutable, so the staging
        // Vecs' growth slack must not survive into residency (#2246).
        FileElements {
            decls: self.decls.finish(),
            const_creations: self.const_creations.finish(),
            containers: self.named_containers.finish(),
            container_order: self.container_order.into_boxed_slice(),
            decl_order: self.decl_order.into_boxed_slice(),
            extension_faces: self.extension_faces.into_boxed_slice(),
            duplicates: self.duplicates.into_boxed_slice(),
            wildcard_duplicates: self.wildcard_dups.into_boxed_slice(),
            arity_violations: self.arity_violations.into_boxed_slice(),
            anon_methods: self.anon_methods.into_boxed_slice(),
            augmentations: self.augmentations.into_boxed_slice(),
            decl_kinds: self.decl_kinds.into_boxed_slice(),
            formal_annotations: finish_nested(self.formal_annotations),
            ctor_annotations: finish_nested(self.ctor_annotations),
            library_annotations: self.library_annotations.into_boxed_slice(),
            type_args: self.type_args,
        }
    }
}

/// The claim tier of a named container kind — the container slice of the
/// `TIER_*` order [`Builder::declare_top`] applies (upstream Dart SDK
/// source, `LibraryDeclarations`, scope.dart:317-326: enums → extensions →
/// extension types → mixins → classes).
fn container_tier(kind: ContainerKind) -> u8 {
    match kind {
        ContainerKind::Enum => TIER_ENUM,
        ContainerKind::Extension => TIER_EXTENSION,
        ContainerKind::ExtensionType => TIER_EXTENSION_TYPE,
        ContainerKind::Mixin => TIER_MIXIN,
        ContainerKind::Class => TIER_CLASS,
    }
}

/// `base` followed by every spelling of `add` it lacks — a fragment's
/// declaration-order list joined onto its element's (enum constants,
/// constructor selectors, clause edges). Order is the element's: the
/// introduction first, then each fragment as it closes
/// ([`Builder::fold_fragment`]).
fn union(base: &[StringId], add: &[StringId]) -> Box<[StringId]> {
    let mut names: Vec<StringId> = base.to_vec();
    for name in add {
        if !names.contains(name) {
            names.push(*name);
        }
    }
    names.into_boxed_slice()
}

/// [`union`] with the clause's parallel written-args column: a name
/// already present keeps the earlier row — the keep-first rule the names
/// get (an augment re-mentioning the introduction's clause face adds no
/// new instantiation fact); a fragment's new name joins with its own
/// arguments. A short args column (a pre-#3847 restored payload) reads as
/// `EMPTY` at its missing entries — the additive-default posture.
fn union_args(
    base: &[StringId],
    base_args: &[ArgListId],
    add: &[StringId],
    add_args: &[ArgListId],
) -> (Box<[StringId]>, Box<[ArgListId]>) {
    let mut names: Vec<StringId> = base.to_vec();
    let mut args: Vec<ArgListId> = base_args.to_vec();
    args.resize(names.len(), ArgListId::EMPTY);
    for (at, name) in add.iter().enumerate() {
        if !names.contains(name) {
            names.push(*name);
            args.push(add_args.get(at).copied().unwrap_or(ArgListId::EMPTY));
        }
    }
    (names.into_boxed_slice(), args.into_boxed_slice())
}

/// Seals a nested owner-keyed builder (`name → name → value`) into the
/// model's immutable map — the side-map columns keep-first at both levels,
/// sealed at exact length like every other finished face.
fn finish_nested<V: Clone>(builder: NameMapBuilder<NameMapBuilder<V>>) -> NameMap<NameMap<V>> {
    let outer = builder.finish();
    let rows: Vec<(StringId, NameMap<V>)> = outer
        .iter()
        .map(|(name, inner)| (*name, inner.clone().finish()))
        .collect();
    NameMap::from_iter(rows)
}

/// The [`ParserListener`] implementation feeding a `Builder`: driven
/// through the parse multiplexer — standalone in [`collect`], or fanned
/// out with the engine's other apply-side consumers — and finished into
/// the element model once the parse ends.
pub struct DeclarationCollector<'src, 'tab> {
    builder: Builder<'src, 'tab>,
}

impl<'src, 'tab> DeclarationCollector<'src, 'tab> {
    /// Builds the collector over the `source`/`tokens` pair the parser
    /// reads, interning every declaration name into `strings`.
    pub fn new(source: &'src str, tokens: &'tab TokenTable, strings: &'src StringTable) -> Self {
        Self {
            builder: Builder::new(source, tokens, strings),
        }
    }

    /// Reclaims the element model. The multiplexer only borrows the
    /// collector, so [`collect`] and the engine's fan-out both call this
    /// on a listener whose parse has fully ended — the builder hands over
    /// by value.
    #[must_use]
    pub fn finish(self) -> FileElements {
        self.builder.finish()
    }
}

/// Parses one compilation unit and returns what it declares.
///
/// `tokens` must be the scan of `source` (the parser reads lexemes through
/// the same pair); `strings` receives every interned declaration name and
/// must be the table the caller resolves ids against afterwards.
pub fn collect(
    source: &str,
    tokens: &TokenTable,
    features: ParserFeatures,
    strings: &StringTable,
) -> FileElements {
    let mut collector = DeclarationCollector::new(source, tokens, strings);
    Parser::new(source, tokens, features, &mut collector).parse_unit();
    collector.finish()
}

/// The declared class-modifier facts of one container — the resolution
/// graph's `declare_class` feed shape (`dartq_resolution::modifiers`). The
/// kind mapping is the official element-model split: enums carry no
/// modifier face at all, mixins carry only `base`, and a `mixin class` is
/// [`DeclKind::Class`] with the flag set.
#[must_use]
pub fn container_modifiers(container: &Container) -> ClassModifiers {
    ClassModifiers {
        kind: match container.kind {
            // Extensions and extension types are not class-modifier
            // carriers; the flags are always false on them.
            ContainerKind::Class | ContainerKind::Extension | ContainerKind::ExtensionType => {
                DeclKind::Class
            }
            ContainerKind::Mixin => DeclKind::Mixin,
            ContainerKind::Enum => DeclKind::Enum,
        },
        is_abstract: container.is_abstract,
        is_base: container.is_base,
        is_final: container.is_final,
        is_interface: container.is_interface,
        is_sealed: container.sealed,
        is_mixin_class: container.is_mixin_class,
    }
}

impl ParserListener for DeclarationCollector<'_, '_> {
    // Directive boundaries: an annotated directive (`@Deprecated import ...`)
    // fires its metadata first and no declaration event after — its
    // annotations bind to the directive and drop here.
    fn begin_import(&mut self, _token: Token) {
        self.builder.drop_pending_annotations();
    }

    fn begin_export(&mut self, _token: Token) {
        self.builder.drop_pending_annotations();
    }

    fn begin_part(&mut self, _token: Token) {
        self.builder.drop_pending_annotations();
    }

    fn begin_library_name(&mut self, _token: Token) {
        // `@deprecated library lib;` — the directive's own star is the
        // whole-file frontier the member-use reporter reads (upstream's
        // frontier detector pushes the LIBRARY element's tags like any
        // declaration's). Take it instead of dropping.
        self.builder.library_annotations = std::mem::take(&mut self.builder.pending_annotations);
    }

    fn begin_library_augmentation(&mut self, _augment_kw: Token, _library_keyword: Token) {
        self.builder.drop_pending_annotations();
    }

    fn begin_class_declaration(
        &mut self,
        _begin: Token,
        abstract_kw: Option<Token>,
        sealed_kw: Option<Token>,
        base_kw: Option<Token>,
        interface_kw: Option<Token>,
        final_kw: Option<Token>,
        augment_kw: Option<Token>,
        mixin_kw: Option<Token>,
        name: Token,
    ) {
        let sealed = sealed_kw.is_some();
        let builder = &mut self.builder;
        let name = builder.capture_name(name);
        builder.declaring_augment = augment_kw.is_some();
        builder.open_container(ContainerKind::Class, name, MicroKind::Class);
        if sealed {
            builder.mark_sealed();
        }
        if abstract_kw.is_some() {
            builder.mark_abstract();
        }
        builder.mark_modifier(|open| {
            open.is_base = base_kw.is_some();
            open.is_interface = interface_kw.is_some();
            open.is_final = final_kw.is_some();
            open.is_mixin_class = mixin_kw.is_some();
        });
        if let Some(kw) = augment_kw {
            let span = builder.span_of(kw);
            let modifiers = AugmentModifiers {
                abstract_kw: abstract_kw.map(|t| builder.span_of(t)),
                base_kw: base_kw.map(|t| builder.span_of(t)),
                final_kw: final_kw.map(|t| builder.span_of(t)),
                interface_kw: interface_kw.map(|t| builder.span_of(t)),
                sealed_kw: sealed_kw.map(|t| builder.span_of(t)),
                mixin_kw: mixin_kw.map(|t| builder.span_of(t)),
            };
            let (names, bounds) = {
                let open = builder.containers.last().expect("just opened");
                (
                    open.type_param_names.clone(),
                    open.type_param_bounds.clone(),
                )
            };
            let type_params = builder.zip_type_var_rows(&names, &bounds);
            if let Some(open) = builder.containers.last_mut() {
                open.augment_kw = Some(span);
                open.augment_modifiers = modifiers;
                open.augment_type_params = type_params;
            }
        }
    }

    fn handle_class_header(&mut self, _begin: Token, _class: Token, _native: Option<Token>) {
        self.builder.end_header_window();
    }

    /// An unannotated declaration boundary: the star carried no
    /// annotation, so anything still pending binds to nothing and drops
    /// (recovery residue between declarations included).
    fn end_metadata_star(&mut self, count: usize) {
        if count == 0 {
            self.builder.drop_pending_annotations();
        }
    }

    /// Seals the open annotation: the span widens back to the `@` sign
    /// (`begin`), the official annotation-anchored report position; the
    /// argument group's text rides along when the group parsed (`end`).
    fn end_metadata(&mut self, begin: Token, _period_before_name: Option<Token>, end: Token) {
        let at_offset = begin.range.offset;
        self.builder.seal_annotation(at_offset, end);
    }

    fn end_class_declaration(&mut self, _begin: Token, _end: Token) {
        self.builder.close_container();
    }

    fn begin_named_mixin_application(
        &mut self,
        _begin: Token,
        abstract_kw: Option<Token>,
        sealed_kw: Option<Token>,
        base_kw: Option<Token>,
        interface_kw: Option<Token>,
        final_kw: Option<Token>,
        augment_kw: Option<Token>,
        mixin_kw: Option<Token>,
        name: Token,
    ) {
        let builder = &mut self.builder;
        let name = builder.capture_name(name);
        builder.declaring_augment = augment_kw.is_some();
        builder.open_container(ContainerKind::Class, name, MicroKind::Class);
        if abstract_kw.is_some() {
            builder.mark_abstract();
        }
        builder.mark_modifier(|open| {
            open.is_base = base_kw.is_some();
            open.is_interface = interface_kw.is_some();
            open.is_final = final_kw.is_some();
            open.sealed = sealed_kw.is_some();
            // `mixin class X = Y with Z` keeps the mixin-class bit — the
            // header's `mixin` keyword distinguishes the alias form from a
            // plain `class X = Y with Z`.
            open.is_mixin_class = mixin_kw.is_some();
            // The `= ` form itself marks the container a mixin application
            // — the upstream element's `isMixinApplication` flag.
            open.is_mixin_application = true;
        });
        // A named mixin application is never a valid augmentation target:
        // every `augment` of the name reports
        // `augmentation_of_mixin_application_class` (the oracle's merge rule
        // refuses the fragment chain, element_builder.dart:244-250).
        if let Some((container, name_range)) = name {
            // Introductory mixin applications only: an augment-spelled
            // `augment class B = A with M;` must not register a target row
            // (the merge rule reads the intro's mixin-application bit).
            if !builder.declaring_augment {
                builder.decl_kinds.push(AugTarget {
                    container: None,
                    name: container,
                    kind: AugKind::Class,
                    is_final: false,
                    is_mixin_application: true,
                    is_const: false,
                    is_factory: false,
                    is_complete: false,
                    head_range: None,
                    name_range,
                });
            }
        }
        if let Some(kw) = augment_kw {
            let span = builder.span_of(kw);
            let modifiers = AugmentModifiers {
                abstract_kw: abstract_kw.map(|t| builder.span_of(t)),
                base_kw: base_kw.map(|t| builder.span_of(t)),
                final_kw: final_kw.map(|t| builder.span_of(t)),
                interface_kw: interface_kw.map(|t| builder.span_of(t)),
                sealed_kw: sealed_kw.map(|t| builder.span_of(t)),
                mixin_kw: None,
            };
            let (names, bounds) = {
                let open = builder.containers.last().expect("just opened");
                (
                    open.type_param_names.clone(),
                    open.type_param_bounds.clone(),
                )
            };
            let type_params = builder.zip_type_var_rows(&names, &bounds);
            if let Some(open) = builder.containers.last_mut() {
                open.augment_kw = Some(span);
                open.augment_modifiers = modifiers;
                open.augment_type_params = type_params;
            }
        }
    }

    fn end_named_mixin_application(
        &mut self,
        _begin: Token,
        _class: Token,
        _equals: Token,
        _implements: Option<Token>,
        _end: Token,
    ) {
        let builder = &mut self.builder;
        // No header-closing event fires for a mixin application: the
        // buffered `with`/`implements` names commit here, before the
        // container closes and would drop them.
        builder.end_header_window();
        builder.close_container();
    }

    fn begin_mixin_declaration(
        &mut self,
        _begin: Token,
        augment_kw: Option<Token>,
        base_kw: Option<Token>,
        mixin: Token,
        name: Token,
    ) {
        let builder = &mut self.builder;
        let name = builder.capture_name(name);
        builder.declaring_augment = augment_kw.is_some();
        builder.open_container(ContainerKind::Mixin, name, MicroKind::Mixin);
        // `base` is the only legal mixin modifier, and the plain-`mixin`
        // dispatch consumes it in the walk lookahead without forwarding it
        // (the head reaches this event modifierless), so recover it from the
        // token stream: `base` sits immediately before the `mixin` keyword
        // exactly when the modifier row wrote it — no other token can stand
        // between a declaration's modifier and its head keyword. The `mixin`
        // keyword is always a scanned token (the dispatch cursor sits on
        // it), so `id - 1` addresses its real predecessor.
        let wrote_base = base_kw.is_some()
            || mixin
                .id
                .checked_sub(1)
                .and_then(|previous| builder.tokens.get(previous as usize))
                .is_some_and(|token| token.kind == TokenKind::Keyword(Keyword::Base));
        builder.mark_modifier(|open| open.is_base = wrote_base);
        if let Some(kw) = augment_kw {
            let span = builder.span_of(kw);
            let base_span = base_kw.map(|t| builder.span_of(t));
            let (names, bounds) = {
                let open = builder.containers.last().expect("just opened");
                (
                    open.type_param_names.clone(),
                    open.type_param_bounds.clone(),
                )
            };
            let type_params = builder.zip_type_var_rows(&names, &bounds);
            if let Some(open) = builder.containers.last_mut() {
                open.augment_kw = Some(span);
                open.augment_modifiers = AugmentModifiers {
                    base_kw: base_span,
                    ..AugmentModifiers::default()
                };
                open.augment_type_params = type_params;
            }
        }
    }

    fn end_mixin_declaration(&mut self, _begin: Token, _end: Token) {
        self.builder.close_container();
    }

    fn begin_enum_declaration(
        &mut self,
        _begin: Token,
        augment_kw: Option<Token>,
        _enum_keyword: Token,
        name: Token,
    ) {
        let builder = &mut self.builder;
        let name = builder.capture_name(name);
        builder.declaring_augment = augment_kw.is_some();
        builder.open_container(ContainerKind::Enum, name, MicroKind::Enum);
        if let Some(kw) = augment_kw {
            let span = builder.span_of(kw);
            let (names, bounds) = {
                let open = builder.containers.last().expect("just opened");
                (
                    open.type_param_names.clone(),
                    open.type_param_bounds.clone(),
                )
            };
            let type_params = builder.zip_type_var_rows(&names, &bounds);
            if let Some(open) = builder.containers.last_mut() {
                open.augment_kw = Some(span);
                open.augment_type_params = type_params;
            }
        }
    }

    fn end_enum_declaration(
        &mut self,
        _begin: Token,
        _enum_keyword: Token,
        _left_brace: Token,
        _member_count: usize,
        _end: Token,
    ) {
        self.builder.close_container();
    }

    fn handle_enum_header(
        &mut self,
        _augment: Option<Token>,
        _enum_keyword: Token,
        _left_brace: Token,
    ) {
        self.builder.end_header_window();
    }

    /// Enum-element entry into the implicit constructor reference
    /// (`b<String>` of `enum E<T> { b<String>('x'); }` — the event only
    /// fires there, `parseEnumElement`'s own arm): the constant's written
    /// type-argument group instantiates the enum head, so the enclosing
    /// enum's own name is latched as the pending type head — the shared
    /// #610 capture then builds `E<args>` for
    /// `end_constructor_reference` to seal into the constant's
    /// [`MemberEntry::var_ty`] (upstream `enumField.type`,
    /// `AnalyzerEnumOperations.getEnumElementType`).
    fn handle_no_type_name_in_constructor_reference(&mut self, token: Token) {
        let builder = &mut self.builder;
        let Some(open) = builder.containers.last() else {
            return;
        };
        if open.kind != ContainerKind::Enum
            || builder.pending_member.is_some()
            || builder.ctor_open.is_some()
            || builder.pending_top.is_some()
            || builder.pending_typedef.is_some()
            || builder.formal_depth != 0
        {
            return;
        }
        let Some((enum_name, _)) = open.name else {
            return;
        };
        builder.enum_const_ref = true;
        builder.pending_type_head = Some((enum_name, builder.span_of(token)));
    }

    /// Enum-element exit: the constant's declared instantiation seals into
    /// its member row — a written argument group's captured tree
    /// (`b<String>` → `E<String>`), an argument-less constant on a
    /// generic enum instantiates to the declared bounds like any raw
    /// receiver (`b` of `enum E<T extends num>` → `E<num>` — the
    /// `instantiateToBounds` face the oracle's `enumField.type`
    /// substitutes: `isSubtypeOf(E<T>, X)` reduces to the bound's own
    /// ask), and a non-generic enum keeps the bare head. A
    /// non-enum-context reference (every `end_constructor_reference`
    /// outside the element window) disarms without touching the row.
    fn end_constructor_reference(
        &mut self,
        _start: Token,
        _period_before_name: Option<Token>,
        _end: Token,
        _context: ConstructorReferenceContext,
    ) {
        let builder = &mut self.builder;
        if !builder.enum_const_ref {
            return;
        }
        builder.enum_const_ref = false;
        // A written group left the `E<args>` root in the capture; anything
        // else (no group, a poisoned site) takes the bounds/bare fallback.
        let enum_head = builder
            .containers
            .last()
            .and_then(|open| open.name.map(|(name, _)| name));
        let tree = builder
            .capture
            .as_mut()
            .and_then(|site| site.take_done().into_iter().next());
        let declared = match (enum_head, tree) {
            (Some(name), Some(tree)) => Some(builder.named_from_tree(name, false, tree)),
            (Some(name), None) => {
                let open = builder.containers.last().expect("enum_head read it");
                if open.type_param_names.is_empty() {
                    Some(Ty::named(name))
                } else {
                    // Raw-receiver `instantiateToBounds`: `Ty::Dynamic` for
                    // an absent bound (the bounds buffer's placeholder).
                    let args: Vec<Ty> = open
                        .type_param_bounds
                        .iter()
                        .copied()
                        .chain(std::iter::repeat(Ty::Dynamic))
                        .take(open.type_param_names.len())
                        .collect();
                    Some(builder.type_args.named(name, false, &args))
                }
            }
            _ => None,
        };
        // The constant's member row was inserted at `EnumValueDeclaration`
        // (the element's last registered constant is this one — the
        // constants parse in declaration order, members after).
        if let Some(ty) = declared
            && let Some(open) = builder.containers.last_mut()
            && let Some(&constant) = open.enum_constants.last()
        {
            let entry = open.members.or_insert_with(constant, || MemberEntry {
                kind: MemberKind::Field,
                // The per-constant `augment` fact lands at
                // `handle_enum_element`, which fires after this event.
                is_augment: false,
                is_static: true,
                is_abstract: false,
                is_external: false,
                is_final: false,
                // Every enum constant is const (element_builder.dart:1469).
                is_const: true,
                covariant: false,
                type_params: 0,
                type_param_names: Box::default(),
                type_param_bounds: Box::default(),
                var_ty: Ty::UNKNOWN,
                return_ty: Ty::UNKNOWN,
                formals: None,
                annotations: Box::default(),
                name_range: MemberEntry::MISSING_NAME_RANGE,
            });
            entry.var_ty = ty;
        }
        // Any still-armed pair or leftover head is element noise: the
        // constant consumed its window.
        builder.pending_type_head = None;
        builder.armed_ty = None;
        builder.armed_ty_range = None;
        builder.armed_tree = None;
    }

    /// Enum-element exit: the constant's own `augment` keyword lands on its
    /// member row — upstream `fieldFragment.isAugmentation =
    /// constant.augmentKeyword != null` (`element_builder.dart:1468`), a
    /// PER-CONSTANT fact the insert at `EnumValueDeclaration` could not see
    /// (the constant's `augment` token parses ahead of its name, while this
    /// event fires after its constructor invocation). A constant of an
    /// `augment enum` that carries no keyword of its own is an introductory
    /// fragment of the merged element upstream — it claims its induced
    /// getter like any introduction, so the suppressed claim replays here.
    fn handle_enum_element(&mut self, _begin: Token, augment: Option<Token>) {
        let builder = &mut self.builder;
        let per_constant_augment = augment.is_some();
        let mut claim: Option<(StringId, SourceRange)> = None;
        if let Some(open) = builder.containers.last_mut()
            && open.kind == ContainerKind::Enum
            && let Some(&constant) = open.enum_constants.last()
        {
            // The member row was inserted at `EnumValueDeclaration` —
            // `or_insert_with` lands on that existing slot (no insert
            // fires; the fallback just mirrors the constant's shape).
            let entry = open.members.or_insert_with(constant, || MemberEntry {
                kind: MemberKind::Field,
                is_augment: false,
                is_static: true,
                is_abstract: false,
                is_external: false,
                is_final: false,
                is_const: true,
                covariant: false,
                type_params: 0,
                type_param_names: Box::default(),
                type_param_bounds: Box::default(),
                var_ty: Ty::UNKNOWN,
                return_ty: Ty::UNKNOWN,
                formals: None,
                annotations: Box::default(),
                name_range: MemberEntry::MISSING_NAME_RANGE,
            });
            entry.is_augment = per_constant_augment;
            if !per_constant_augment && builder.declaring_augment {
                claim = Some((constant, entry.name_range));
            }
        }
        if let Some((constant, range)) = claim {
            builder.member_dup_claim(constant, true, DUP_GETTER, range);
        }
    }

    fn handle_mixin_header(&mut self, _mixin: Token) {
        self.builder.end_header_window();
    }

    fn begin_extension_declaration(
        &mut self,
        augment_kw: Option<Token>,
        _extension_keyword: Token,
        name: Option<Token>,
    ) {
        let builder = &mut self.builder;
        let name = name.and_then(|token| builder.capture_name(token));
        builder.declaring_augment = augment_kw.is_some();
        builder.open_container(ContainerKind::Extension, name, MicroKind::Extension);
        if let Some(kw) = augment_kw {
            let span = builder.span_of(kw);
            let (names, bounds) = {
                let open = builder.containers.last().expect("just opened");
                (
                    open.type_param_names.clone(),
                    open.type_param_bounds.clone(),
                )
            };
            let type_params = builder.zip_type_var_rows(&names, &bounds);
            if let Some(open) = builder.containers.last_mut() {
                open.augment_kw = Some(span);
                open.augment_type_params = type_params;
            }
        }
    }

    fn end_extension_declaration(
        &mut self,
        _begin: Token,
        _extension_keyword: Token,
        _on: Option<Token>,
        _end: Token,
    ) {
        self.builder.close_container();
    }

    fn begin_extension_type_declaration(
        &mut self,
        augment_kw: Option<Token>,
        _extension_keyword: Token,
        name: Token,
    ) {
        let builder = &mut self.builder;
        let name = builder.capture_name(name);
        builder.declaring_augment = augment_kw.is_some();
        builder.open_container(ContainerKind::ExtensionType, name, MicroKind::Extension);
        if let Some(kw) = augment_kw {
            let span = builder.span_of(kw);
            let (names, bounds) = {
                let open = builder.containers.last().expect("just opened");
                (
                    open.type_param_names.clone(),
                    open.type_param_bounds.clone(),
                )
            };
            let type_params = builder.zip_type_var_rows(&names, &bounds);
            if let Some(open) = builder.containers.last_mut() {
                open.augment_kw = Some(span);
                open.augment_type_params = type_params;
            }
        }
    }

    fn end_extension_type_declaration(
        &mut self,
        _begin: Token,
        _augment_kw: Option<Token>,
        _extension_keyword: Token,
        _type_keyword: Token,
        _end: Token,
    ) {
        self.builder.close_container();
    }

    fn handle_class_extends(&mut self, extends: Option<Token>, _count: usize) {
        // The supertype's type events fired before this event (official
        // `parseClassExtendsSeenExtendsClause`), so the buffered header
        // reference — present only with `extends` — is the edge.
        self.builder.commit_super_candidate();
        // The augmentation face's extends-presence capture: the keyword's
        // span rides the open container only when it is an augmentation.
        let extends_span = extends.map(|kw| self.builder.span_of(kw));
        if let (Some(span), Some(open)) = (extends_span, self.builder.containers.last_mut())
            && open.augment_kw.is_some()
        {
            open.augment_extends = Some(span);
        }
    }

    fn handle_named_mixin_application_with_clause(&mut self, with: Token) {
        // The head type fired between `begin_named_mixin_application` and
        // this event; the `with` list itself is not the superclass. Names
        // written before the `with` keyword are head-overflow residue.
        let offset = with.range.offset;
        let builder = &mut self.builder;
        builder.commit_super_candidate();
        builder.commit_header_clause(HeaderClause::With, ClauseClaim::Keyword(offset));
    }

    fn handle_class_with_clause(&mut self, with_keyword: Token) {
        let offset = with_keyword.range.offset;
        self.builder
            .commit_header_clause(HeaderClause::With, ClauseClaim::Keyword(offset));
    }

    fn handle_enum_with_clause(&mut self, with_keyword: Token) {
        let offset = with_keyword.range.offset;
        self.builder
            .commit_header_clause(HeaderClause::With, ClauseClaim::Keyword(offset));
    }

    fn handle_mixin_on(&mut self, _on: Option<Token>, count: usize) {
        self.builder
            .commit_header_clause(HeaderClause::On, ClauseClaim::Trailing(count));
    }

    fn handle_implements(&mut self, _implements: Option<Token>, count: usize) {
        self.builder
            .commit_header_clause(HeaderClause::Implements, ClauseClaim::Trailing(count));
    }

    fn begin_class_or_mixin_or_extension_body(&mut self, kind: DeclarationKind, _token: Token) {
        let builder = &mut self.builder;
        // The header window closes with the body: extension on-types and
        // extension-type representation formals stop being captured. The
        // kind is informational here — the container's own kind decides.
        let _ = kind;
        builder.latch_extension_on_ty();
        builder.header_capture_open = false;
    }

    fn handle_no_class_body(&mut self, _semicolon: Token) {
        self.builder.header_capture_open = false;
    }

    fn handle_no_mixin_body(&mut self, _semicolon: Token) {
        self.builder.header_capture_open = false;
    }

    fn handle_no_enum_body(&mut self, _semicolon: Token) {
        self.builder.header_capture_open = false;
    }

    fn handle_no_extension_body(&mut self, _semicolon: Token) {
        self.builder.latch_extension_on_ty();
        self.builder.header_capture_open = false;
    }

    fn handle_no_extension_type_body(&mut self, _semicolon: Token) {
        self.builder.header_capture_open = false;
    }

    fn handle_type(&mut self, name: Token, question: Option<Token>) {
        let builder = &mut self.builder;
        // Built-in spellings canonicalize exactly like the diagnoser's
        // listener: verdict consumers (`bare_info_of`, the formal tables)
        // would otherwise hand assignability faces an as-written `Named`
        // where the canonical `Ty` is the observable contract (the
        // strict-casts overlay's source/target predicates, the nullability
        // faces). Every other name stays as written. A prefixed
        // annotation's completion joins to the qualified spelling first —
        // the head is `ast.AstNode`, never the bare prefix token.
        let (spelling, qualified_tail) = match builder.join_qualified(name) {
            Some((joined, tail)) => (Some(joined), tail),
            None => (builder.name_of(name), None),
        };
        // The head's own group (if any) closed before this completion;
        // the slot is consumed either way.
        builder.pending_type_head = None;
        // A default-value expression's type references are argument
        // positions, not the formal's annotation: arming them would leave
        // the literal's last type argument in the armed slot
        // (`end_formal_parameter` takes after the default parsed), and the
        // captured formal would carry it (`this.headers = const <String,
        // String>{}` capturing `String`). The annotation itself armed
        // before the name and survives the window.
        let in_default = builder.formal_default_depth > 0;
        // The #610 capture, collector-side: the completing head merges
        // into the open site's root (the re-fired parameterized head
        // carries the trailing `?`), and a single-root tree arms beside
        // the type for the consuming declaration to intern.
        builder.armed_tree = if in_default {
            None
        } else {
            spelling.and_then(|spelling| {
                let mut range = match question {
                    Some(q) => SourceRange {
                        offset: name.range.offset,
                        length: q.range.end() - name.range.offset,
                    },
                    None => name.range,
                };
                // A qualified `p.T` head token is the prefix; the oracle
                // anchors the whole `TypeAnnotation`, so the armed range
                // runs through the continuation's end (or the `?` past it,
                // whichever reaches further).
                if let Some(tail) = qualified_tail {
                    range.length = tail.end().max(range.end()) - range.offset;
                }
                builder.armed_ty_range = Some(range);
                builder.complete_type_site(spelling, question.is_some(), range)
            })
        };
        builder.armed_ty = if in_default {
            builder.armed_ty_range = None;
            None
        } else {
            spelling.map(|spelling| match builder.strings.resolve(spelling) {
                "dynamic" => Ty::Dynamic,
                "void" => Ty::Void,
                "Null" => Ty::Null,
                _ => Ty::Named {
                    name: spelling,
                    nullable: question.is_some(),
                    args: ArgListId::EMPTY,
                },
            })
        };
        // The extension on-latch carries the written type's nullability:
        // the header window is still open here (the latch's own
        // `note_header_reference` never sees the `?`), and the completing
        // spelling matching the latched name pins the flag to that type —
        // body members never reach this (the window closed with the body).
        if self.builder.header_capture_open
            && spelling.is_some()
            && self.builder.extension_on_type == spelling
        {
            self.builder.extension_on_type_nullable = question.is_some();
        }
        // The header window's clause-face capture (#3847): one completed
        // tree per buffered clause name (the same annotation — the name
        // buffered at its identifier, the tree completing here). The gates
        // mirror `note_header_reference`: argument positions
        // (`type_arg_depth`) are parts of the enclosing annotation, an
        // extension-type's representation formal parses inside the primary
        // `()` (`formal_depth`), and a default-value window never carries a
        // clause face. The extends head buffers here too (its window is
        // `in_class_header` for the class family) and the super commit
        // claims it by the same span containment.
        if self.builder.in_class_header
            && self.builder.type_arg_depth == 0
            && self.builder.formal_depth == 0
            && self.builder.formal_default_depth == 0
            && self.builder.record_type_depth == 0
            && let Some(tree) = self.builder.armed_tree.clone()
        {
            self.builder.header_trees.push(tree);
        }
    }
    fn handle_no_type(&mut self, _last_consumed: Token) {
        let builder = &mut self.builder;
        builder.armed_ty = None;
        builder.armed_ty_range = None;
        builder.armed_tree = None;
    }

    fn handle_void_keyword(&mut self, token: Token) {
        let builder = &mut self.builder;
        // A `void` type argument (`List<void>`) is a leaf of the open
        // capture like any named head; outside a capture a stale tree
        // cannot survive the arm. A default-value window's leaves arm
        // nothing (the same posture [`Self::handle_type`] keeps).
        let void_id = builder.strings.intern("void");
        let in_default = builder.formal_default_depth > 0;
        if let Some(site) = builder.capture.as_mut() {
            site.leaf(void_id, false, token.range);
        } else {
            builder.armed_tree = None;
        }
        builder.armed_ty = (!in_default).then_some(Ty::Void);
        builder.armed_ty_range = (!in_default).then_some(token.range);
    }

    fn handle_void_keyword_with_type_arguments(&mut self, _token: Token) {
        let builder = &mut self.builder;
        builder.armed_tree = None;
        let in_default = builder.formal_default_depth > 0;
        builder.armed_ty = (!in_default).then_some(Ty::Void);
        builder.armed_ty_range = (!in_default).then_some(builder.span_of(_token));
    }

    fn begin_formal_parameter_default_value_expression(&mut self, _token: Token) {
        self.builder.formal_default_depth += 1;
    }

    fn end_formal_parameter_default_value_expression(&mut self, _token: Token) {
        let builder = &mut self.builder;
        builder.formal_default_depth = builder.formal_default_depth.saturating_sub(1);
        // The default value is an expression, never the formal's annotation:
        // `handle_type` suppresses the capture inside this window (a
        // construction's `<...>` is an argument position), so a
        // `const Foo<List<int>>()` completes an argument group whose root
        // nobody claims. Drain it here, at the window's own close — a root
        // left standing is a stale sibling for the NEXT annotation's window
        // (`complete_type_site` then sees two roots and drops the tree, and
        // the formal closes that arm from `done` must skip it past a
        // leftover). Dropping, never arming: the expression's shape is not
        // the declared type (the pre-#1482 lie the suppression exists to
        // prevent). An open level keeps its nodes (`void f({void
        // Function(int x = ...)? g})` — the construction folds into the
        // shape's column), so only a stack-empty window drains.
        if let Some(site) = builder.capture.as_mut()
            && site.stack.is_empty()
        {
            let _ = site.take_done();
        }
    }

    fn begin_type_arguments(&mut self, _token: Token) {
        let builder = &mut self.builder;
        builder.type_arg_depth += 1;
        let head = builder.pending_type_head.take();
        match (&mut builder.capture, head) {
            (Some(site), Some((head, range))) => site.begin_group(Some((head, range))),
            // A headless group inside a capture poisons its parent (the
            // sink's discipline); an expression group (`f<int>()`) is
            // never a site.
            (Some(site), None) => site.begin_group(None),
            (None, Some((head, range))) => {
                let mut site = TreeSink::default();
                site.begin_group(Some((head, range)));
                builder.capture = Some(site);
            }
            (None, None) => {}
        }
    }

    fn end_type_arguments(&mut self, _count: usize, begin: Token, end: Token) {
        let builder = &mut self.builder;
        debug_assert!(
            builder.type_arg_depth > 0,
            "unbalanced type-argument events",
        );
        // The parser pairs begin/end events; saturate so a drifted close
        // degrades to "no open group" (keeping the sink seal below) instead
        // of underflowing.
        builder.type_arg_depth = builder.type_arg_depth.saturating_sub(1);
        if let Some(site) = builder.capture.as_mut() {
            site.end_group(SourceRange {
                offset: begin.range.offset,
                length: end.range.end() - begin.range.offset,
            });
        }
    }

    fn begin_function_type(&mut self, _begin: Token) {
        // The function-type capture: the shape's columns open their own
        // level (lazily — the written return type and the formal list fold
        // into a first-class `Ty::Function`, not a poison).
        let builder = &mut self.builder;
        builder
            .capture
            .get_or_insert_with(TreeSink::default)
            .begin_function();
    }

    /// A function-type annotation closed: the level seals and the root
    /// arms like a completed record (`take_armed` interns the shape). The
    /// written `?` rides the variant's `nullable`.
    fn end_function_type(&mut self, function: Token, question: Option<Token>) {
        let builder = &mut self.builder;
        let range = SourceRange {
            offset: function.range.offset,
            length: question.map_or(function.range, |q| q.range).end() - function.range.offset,
        };
        // The close seals the level `begin_function_type` opened; a drifted
        // pair (no function level on top) seals nothing, so the arming below
        // must not claim a root that this close did not push.
        let sealed = builder
            .capture
            .as_ref()
            .is_some_and(super::capture::TreeSink::top_is_function);
        if let Some(site) = builder.capture.as_mut() {
            site.end_function(question.is_some(), range);
        }
        // A top-level function annotation arms itself: no `handle_type`
        // head ever completes the whole shape, so the root moves onto the
        // armed slot here — `take_armed` interns it like a completed
        // named tree. The just-sealed shape is the LAST root, the same
        // last-root discipline `end_record_type` keeps: a type-parameter
        // bound's completed arguments, or a default value's construction
        // (`const Foo<List<int>>()` — the default-value arm suppresses
        // `handle_type`, so that group's root is never armed away), can sit
        // beside it. Requiring a single-root window stranded the real
        // function shape: the formal then kept whatever the annotation had
        // armed on the way in (`bool Function()?` degraded to the `bool`
        // return type alone).
        if sealed
            && let Some(site) = builder.capture.as_mut()
            && site.stack.is_empty()
            && !site.done.is_empty()
        {
            let mut site = builder.capture.take().expect("checked above");
            let tree = site.done.pop().expect("the sealed shape");
            builder.armed_tree = Some(tree);
            builder.armed_ty = None; // `take_armed` converts the function arm.
        }
    }

    fn begin_record_type(&mut self, _left_paren: Token) {
        let builder = &mut self.builder;
        builder.record_type_depth += 1;
        // The record-type capture: the field list opens its own level
        // (lazily — a bare `(int, int) x;` fires no argument-group event,
        // so the sink starts here), and the completed node feeds the
        // declaration's written type like a named head does (#1511: the
        // record shape is a first-class `Ty`, not a poison).
        builder
            .capture
            .get_or_insert_with(TreeSink::default)
            .begin_record();
    }

    fn end_record_type(
        &mut self,
        left_paren: Token,
        question: Option<Token>,
        _count: usize,
        _has_named_fields: bool,
    ) {
        let builder = &mut self.builder;
        let end = question.map_or(left_paren.range, |q| SourceRange {
            offset: left_paren.range.offset,
            length: q.range.end() - left_paren.range.offset,
        });
        let range = SourceRange {
            offset: left_paren.range.offset,
            length: end.end() - left_paren.range.offset,
        };
        builder.record_type_depth = builder.record_type_depth.saturating_sub(1);
        if let Some(site) = builder.capture.as_mut() {
            site.end_record(question.is_some(), range);
        }
        // A top-level record annotation arms itself: no `handle_type` head
        // ever fires for it (the record is the whole type), so the root
        // moves onto the armed slot here — `take_armed` interns it like a
        // completed named tree. The just-completed record is the LAST
        // root: an extension header's type-parameter group (`<T>` before
        // `on (T,)?`) leaves its own roots beside it, and requiring a
        // single-root window dropped every record `on` type into
        // `Ty::Unknown` (the extension body's `this` then read `Object`).
        if let Some(site) = builder.capture.as_mut()
            && site.stack.is_empty()
            && !site.done.is_empty()
        {
            let mut site = builder.capture.take().expect("checked above");
            let tree = site.done.pop().expect("one root");
            builder.armed_tree = Some(tree);
            builder.armed_ty = None; // `take_armed` converts the record arm.
        }
    }

    fn begin_record_type_entry(&mut self, _first: Token) {
        let builder = &mut self.builder;
        builder.record_entry_mark = builder
            .capture
            .as_ref()
            .map_or(0, super::capture::TreeSink::record_entry_mark);
    }

    fn end_record_type_entry(&mut self, last: Token) {
        let builder = &mut self.builder;
        if let Some(site) = builder.capture.as_mut() {
            site.record_entry_end(builder.record_entry_mark, last.range);
        }
    }

    fn handle_no_name(&mut self, token: Token) {
        let builder = &mut self.builder;
        if let Some(site) = builder.capture.as_mut() {
            site.record_field_name(None);
        }
        let _ = token;
    }

    fn end_record_type_named_fields(&mut self, count: usize, _left_brace: Token) {
        let builder = &mut self.builder;
        if let Some(site) = builder.capture.as_mut() {
            site.record_named_region(count);
        }
    }

    #[expect(clippy::too_many_lines)] // long diagnostic-table dispatch
    fn handle_identifier(&mut self, token: Token, context: IdentifierContext) {
        let builder = &mut self.builder;
        // Resolve the name and its span up front: the branches below hold
        // borrows into the builder's state.
        let name_with_range = builder.capture_name(token);
        let name = name_with_range.map(|(name, _)| name);
        match context {
            IdentifierContext::TypeReference | IdentifierContext::TypeReferenceContinuation => {
                let offset = name_with_range.map_or(0, |(_, range)| range.offset);
                // The annotation head awaits its argument group (the
                // collector-side #610 capture). A continuation never
                // carries one — a prefixed `p.C` completes its type
                // through the head token's own `handle_type`.
                if context == IdentifierContext::TypeReference {
                    builder.pending_type_head = name_with_range;
                }
                // The qualified head's continuation fills the innermost open
                // latch (`ast` latched at `PrefixedTypeReference`, `AstNode`
                // joins it here); a synthetic continuation carries no
                // honest name and leaves the entry empty.
                if context == IdentifierContext::TypeReferenceContinuation
                    && let Some(entry) = builder.pending_qualified.last_mut()
                    && entry.2 == StringId::NONE
                    && let Some((name, range)) = name_with_range
                {
                    entry.2 = name;
                    entry.3 = Some(range);
                    // The qualified head's own argument group opens on the
                    // next token (`p.M<int>`): `begin_type_arguments` reads
                    // `pending_type_head`, which the bare `TypeReference`
                    // arm above never latched for a prefixed head — the
                    // prefix token fired `PrefixedTypeReference` instead.
                    // Arm the joined spelling anchored at the prefix token
                    // so the group seals a `p.M` node the completing
                    // `handle_type` re-fire merges onto (`site.leaf` pairs
                    // head name + range offset — both must match the
                    // qualified completion's). A synthetic prefix spells no
                    // head to arm.
                    let (prefix, prefix_range) = (entry.1, entry.4);
                    if prefix != StringId::NONE {
                        let joined = format!(
                            "{}.{}",
                            builder.strings.resolve(prefix),
                            builder.strings.resolve(name)
                        );
                        let head = builder.strings.intern(&joined);
                        builder.pending_type_head = Some((
                            head,
                            SourceRange {
                                offset: prefix_range.offset,
                                length: range.end() - prefix_range.offset,
                            },
                        ));
                    }
                }
                builder.note_header_reference(context, name, offset);
            }
            IdentifierContext::PrefixedTypeReference => {
                // The prefix token of a `p.T` annotation: the same token
                // completes the type at `handle_type`, where
                // `join_qualified` matches it by id. A fresh reference
                // pushes its own entry — an enclosing head's entry (the
                // outer `core.List` while its `<core.int>` argument parses)
                // stays latched for that head's completion. A synthetic
                // prefix (no honest name) still owns an entry, so its
                // continuation never fills an enclosing head's; the entry
                // spells nothing (`StringId::NONE` prefix).
                if builder.pending_qualified.len() == MAX_OPEN_QUALIFIED {
                    builder.pending_qualified.remove(0);
                }
                let (prefix, range) = name_with_range.unwrap_or((StringId::NONE, token.range));
                builder
                    .pending_qualified
                    .push((token.id, prefix, StringId::NONE, None, range));
            }
            IdentifierContext::TopLevelFunctionDeclaration => {
                // The return type parsed between the begin event and the
                // name; the armed type is it.
                let armed = builder.take_armed();
                let armed_range = builder.armed_ty_range.take();
                if let Some(pending) = &mut builder.pending_top {
                    pending.name = name_with_range;
                    pending.return_ty = armed;
                }
                if let Some(pending) = &mut builder.pending_aug {
                    pending.return_ty = (armed != Ty::UNKNOWN).then_some(armed);
                    pending.return_ty_range = armed_range;
                }
            }
            IdentifierContext::MethodDeclaration => {
                // The return type parsed between the begin event and the
                // name; the armed type is it. Operators never re-fire
                // their name here — their return types stay unknown.
                let armed = builder.take_armed();
                let armed_range = builder.armed_ty_range.take();
                if let Some(pending) = &mut builder.pending_member {
                    pending.return_ty = armed;
                }
                if let Some(pending) = &mut builder.pending_aug {
                    pending.return_ty = (armed != Ty::UNKNOWN).then_some(armed);
                    pending.return_ty_range = armed_range;
                }
                // A factory declaration's name is a constructor shape:
                // matching the container it is the unnamed face
                // (`factory G()`); a mismatched selector opens the capture
                // so the `.name` continuation rewrites it (`factory
                // G.named()`), else `end_factory` registers the spelling.
                if builder.factory_ctor_open
                    && let Some((name, _)) = name_with_range
                    && let Some(open) = builder.containers.last()
                {
                    // The bare `new` spelling is the unnamed constructor's
                    // own name: `factory new()` (the
                    // FACTORY_CONSTRUCTOR_NEW_NAME recovery head) IS the
                    // unnamed face, so `K()` stays callable after it. The
                    // dotted shape (`factory new.named()`) replaces the
                    // capture at its own name event — the unnamed face
                    // stays absent there.
                    let is_unnamed = open.name.is_some_and(|(container, _)| container == name)
                        || builder.strings.resolve(name) == "new";
                    builder.ctor_open = Some(CtorCapture {
                        named: Vec::new(),
                        has_unnamed: is_unnamed,
                        completion: false,
                    });
                    builder.factory_ctor_head = (!is_unnamed).then_some(name);
                }
            }
            IdentifierContext::MethodDeclarationContinuation => {
                builder.note_constructor_continuation(name);
            }
            IdentifierContext::TopLevelVariableDeclaration
            | IdentifierContext::FieldDeclaration => {
                if let Some((name, range)) = name_with_range {
                    let mut ty = builder.field_group_ty();
                    // An unannotated declarator's initializer infers its
                    // type at the declaration site — the numeric face the
                    // collector can read from the bytes alone (the
                    // buffer-size idiom `static const kDefaultBufferSize
                    // = 1024 * 1024` answers `int`), and the typed
                    // collection literal's written arguments (`final
                    // _commands = <String, Command<T>>{}` answers
                    // `Map<String, Command<T>>`; every use site's member
                    // table then carries it). An instance field keeps
                    // `Unknown` instead: the oracle's implicit-type slot
                    // (`fieldFragment.hasImplicitType`,
                    // element_builder.dart:2099) is the instance-member
                    // inferrer's trigger — it infers from the overridden
                    // combined signature and never reads the initializer
                    // (instance_member_inferrer.dart:104-135), so baking
                    // the byte-scan face in here would feed the declared
                    // side of the override check a type the oracle never
                    // computed. The diagnosing pass's own initializer
                    // inference answers the read faces through the
                    // inferred-type overlay.
                    if ty == Ty::UNKNOWN
                        && (context == IdentifierContext::TopLevelVariableDeclaration
                            || builder.field_static.unwrap_or(false))
                        && let Some(inferred) = {
                            // The byte scanners read source bytes, so they
                            // anchor at the name's byte end (the token
                            // table's own projection — a non-ASCII character
                            // earlier in the unit shifts it off the UTF-16
                            // span).
                            let name_end = builder.byte_end_of(token);
                            builder
                                .numeric_initializer_ty(name_end)
                                .or_else(|| builder.typed_literal_initializer_ty(name_end))
                                .or_else(|| builder.creation_initializer_ty(name_end))
                        }
                    {
                        ty = inferred;
                    }
                    let is_static = builder.field_static.unwrap_or(false);
                    let is_abstract = builder.field_abstract;
                    let is_external = builder.field_external;
                    let is_final = builder.field_final;
                    let field_covariant = builder.field_covariant;
                    let field_late = builder.field_late;
                    let name_end = builder.byte_end_of(token);
                    // The `late final` initializer face (`definesSetter`
                    // reads it): computed before the container borrow
                    // below, which `open` holds across the member insert.
                    let has_init = builder.has_initializer(name_end);
                    if context == IdentifierContext::TopLevelVariableDeclaration {
                        if builder.top_const_group
                            && let Some(face) = builder.const_creation_face(name_end)
                        {
                            builder.const_creations.insert(name, face);
                        }
                        // The target-kind row every INTRODUCTORY top-level
                        // variable contributes: the induced-setter face
                        // reads the finality (`final` induces no setter).
                        // An `augment` group chains through its own
                        // AugmentDecl row — it is never a target.
                        if !builder.declaring_augment {
                            builder.decl_kinds.push(AugTarget {
                                container: None,
                                name,
                                kind: AugKind::TopLevelVar,
                                is_final,
                                is_mixin_application: false,
                                // The group's real `const` bit — the
                                // `augments_constant_variable` target fact.
                                is_const: builder.field_const.is_some(),
                                is_factory: false,
                                // The induced accessors' completeness:
                                // `external || !abstract` — under the
                                // augmentations experiment an `abstract`
                                // top-level variable parses and its induced
                                // accessors stay incomplete.
                                is_complete: builder.field_external || !builder.field_abstract,
                                head_range: None,
                                name_range: range,
                            });
                        }
                        if let Some(augment_kw) = builder.field_augment {
                            let group_ty = builder.field_group_ty();
                            builder.augmentations.push(AugmentDecl {
                                kind: AugKind::TopLevelVar,
                                name,
                                display_name: name,
                                name_range: range,
                                augment_kw,
                                container: None,
                                is_static: false,
                                is_final: builder.field_final,
                                modifiers: AugmentModifiers::default(),
                                extends_kw: None,
                                type_params: Box::new([]),
                                type_params_close: None,
                                return_ty: (group_ty != Ty::UNKNOWN).then_some(group_ty),
                                return_ty_range: builder.field_group_ty_range,
                                formals: Box::new([]),
                                parens: None,
                                group_open: None,
                                // `const` on the augmenting variable — the
                                // `constant_variable_augmentation` fact.
                                const_kw: builder.field_const,
                                factory_kw: None,
                                // The induced accessor's completeness:
                                // `external || !abstract` (upstream
                                // `TopLevelVariableFragmentImpl`'s induced
                                // getter/setter `isComplete`).
                                is_complete: builder.field_external || !builder.field_abstract,
                            });
                        }
                        let getter_reported = builder.declare_top(
                            name,
                            range,
                            TopDecl {
                                kind: MicroKind::TopLevelVar,
                                type_params: 0,
                                type_param_names: Box::new([]),
                                type_param_bounds: Box::new([]),
                                var_ty: ty,
                                return_ty: Ty::UNKNOWN,
                                formals: None,
                                // The group star latched at `begin_fields`
                                // (`@deprecated int a, b;` annotates both
                                // declarators) — a top-level variable's
                                // star IS the declaration's, so the use-face
                                // reporter reads it off the decl row.
                                annotations: builder.field_annotations.clone().into_boxed_slice(),
                            },
                            // A variable claims through its induced getter —
                            // the oracle's `library.getters` tier, ahead of
                            // every container kind.
                            TIER_ACCESSOR,
                        );
                        // The induced setter joins `definedSetters` — a
                        // non-final top-level variable claims `name=` so a
                        // later `set name` reports the `f=` face (upstream
                        // `declaredElement.definesSetter`, checkUnit
                        // TopLevelVariableDeclaration arm): every
                        // non-final variable, plus `late final` only while
                        // the declarator carries no initializer. `const`
                        // groups set `top_const_group`, not `field_final`
                        // — fold it into the finality here.
                        // The `_reportedTokens` gate (upstream
                        // _checkDuplicateFragmentIdentifier — the name
                        // token already reported by the getter claim
                        // absorbs the setter check): a collided getter
                        // skips the setter claim ENTIRELY — no check and
                        // no `definedSetters` insert, so `int x; int x;`
                        // emits `x` only and a following `set x` still
                        // collides against the FIRST variable's claim.
                        let effectively_final = is_final || builder.top_const_group;
                        if !getter_reported
                            && (!effectively_final || (field_late && is_final && !has_init))
                        {
                            let setter = builder.setter_spelling(name);
                            builder.declare_top_setter(setter, range);
                        }
                    } else if let Some(open) = builder.containers.last_mut() {
                        // The group's latched star rides every group member
                        // (`@meta int a, b;` annotates both).
                        let annotations = builder.field_annotations.clone().into_boxed_slice();
                        let augmenting = builder.field_augment;
                        // The group's real `const` keyword — read before the
                        // container borrow below (`open` holds it across the
                        // member insert).
                        let group_const = builder.field_const;
                        // The induced-setter fact before the borrow below
                        // (`field.definesSetter` — upstream
                        // member_duplicate_definition_verifier.dart:128-149):
                        // every non-final field, plus `late final` only
                        // while the declarator carries no initializer.
                        let defines_setter = !is_final || (field_late && is_final && !has_init);
                        match open.members.entry(name) {
                            Entry::Vacant(slot) => {
                                slot.insert(MemberEntry {
                                    kind: MemberKind::Field,
                                    // The group's own `augment` keyword — the
                                    // fragment identity the fold and the
                                    // merged duplicate replay read.
                                    is_augment: augmenting.is_some(),
                                    is_static,
                                    is_abstract,
                                    is_external,
                                    is_final,
                                    // The group's real `const` bit
                                    // (`fieldFragment.isConst`), kept apart
                                    // from `is_final` — the augmentation
                                    // const checks read exactly it.
                                    is_const: group_const.is_some(),
                                    covariant: field_covariant,
                                    type_params: 0,
                                    type_param_names: Box::default(),
                                    type_param_bounds: Box::default(),
                                    var_ty: ty,
                                    return_ty: Ty::UNKNOWN,
                                    formals: None,
                                    annotations,
                                    name_range: range,
                                });
                            }
                            // Keep-first: the second field leaves the map
                            // untouched; the duplicate-scope claim below is
                            // the collision surface (the oracle's scope,
                            // not the member map, is what pairs a lone
                            // getter with a lone setter).
                            Entry::Occupied(_) => {}
                        }
                        // The member-scope claims the field's induced
                        // accessors make (getter always, setter when
                        // `definesSetter`). An augment group never checks
                        // nor claims (upstream :307-309 — the augment
                        // fragment returns before the scope claim).
                        let container = open.name.map(|(n, _)| n);
                        if augmenting.is_none() {
                            builder.member_dup_claim(name, is_static, DUP_GETTER, range);
                            if defines_setter {
                                builder.member_dup_claim(name, is_static, DUP_SETTER, range);
                            }
                        }
                        if let Some(augment_kw) = augmenting {
                            builder.augmentations.push(AugmentDecl {
                                kind: AugKind::Field,
                                name,
                                display_name: name,
                                name_range: range,
                                augment_kw,
                                container,
                                is_static,
                                is_final: builder.field_final,
                                modifiers: AugmentModifiers::default(),
                                extends_kw: None,
                                type_params: Box::new([]),
                                type_params_close: None,
                                return_ty: (ty != Ty::UNKNOWN).then_some(ty),
                                return_ty_range: builder.field_group_ty_range,
                                formals: Box::new([]),
                                parens: None,
                                group_open: None,
                                // `const` on the augmenting field group —
                                // the `constant_variable_augmentation`
                                // fact.
                                const_kw: group_const,
                                factory_kw: None,
                                // `external || !abstract` (the field's
                                // induced getter/setter `isComplete`).
                                is_complete: builder.field_external || !builder.field_abstract,
                            });
                        }
                    }
                }
            }
            IdentifierContext::EnumValueDeclaration => {
                if let (Some(open), Some((name, range))) =
                    (builder.containers.last_mut(), name_with_range)
                    && open.kind == ContainerKind::Enum
                {
                    // Enum constants are static fields; a collision is a
                    // same-bit duplicate.
                    open.enum_constants.push(name);
                    // The constant's own star (each value parses its
                    // metadata right before its name).
                    let annotations =
                        std::mem::take(&mut builder.pending_annotations).into_boxed_slice();
                    match open.members.entry(name) {
                        Entry::Vacant(slot) => {
                            slot.insert(MemberEntry {
                                kind: MemberKind::Field,
                                // The constant's own `augment` keyword —
                                // upstream `constant.augmentKeyword != null`
                                // (element_builder.dart:1468). The latch is
                                // populated per constant at
                                // `handle_enum_element`, which fires AFTER
                                // this insert — the row is patched there.
                                is_augment: false,
                                is_static: true,
                                is_abstract: false,
                                is_external: false,
                                is_final: false,
                                // Every enum constant is const (upstream
                                // `isConst = true`, element_builder.dart:1469).
                                is_const: true,
                                covariant: false,
                                type_params: 0,
                                type_param_names: Box::default(),
                                type_param_bounds: Box::default(),
                                var_ty: Ty::UNKNOWN,
                                return_ty: Ty::UNKNOWN,
                                formals: None,
                                annotations,
                                name_range: range,
                            });
                        }
                        // Keep-first; the duplicate-scope claim below is
                        // the collision surface.
                        Entry::Occupied(_) => {}
                    }
                    // An enum constant claims the getter face in the static
                    // scope (upstream pushes the constant's induced getter;
                    // a `get e`/`set e` member pair collides there — the
                    // `E.e1`-face rows of enhanced_enums_error_test).
                    // An augment constant neither checks nor claims.
                    if !builder.declaring_augment {
                        builder.member_dup_claim(name, true, DUP_GETTER, range);
                    }
                }
            }
            IdentifierContext::TypedefDeclaration => {
                if builder
                    .pending_typedef
                    .as_ref()
                    .is_some_and(|pending| pending.name.is_none())
                {
                    // The old-style head's return type parses between
                    // `typedef` and the name (`typedef int fx(int)`) — the
                    // armed type is it, exactly the executable-name latch's
                    // discipline. The modern `=` arm never reads the latch
                    // (its RHS arms and takes later).
                    let armed = builder.take_armed();
                    let pending = builder.pending_typedef.as_mut().expect("checked");
                    pending.name = name_with_range;
                    pending.return_ty = armed;
                }
            }
            IdentifierContext::MetadataReference => {
                if let Some((name, range)) = name_with_range {
                    builder.note_annotation_head(name, range);
                }
            }
            IdentifierContext::MetadataContinuation
            | IdentifierContext::MetadataContinuationAfterTypeArguments => {
                if let Some((name, range)) = name_with_range {
                    builder.note_annotation_segment(name, range);
                }
            }
            IdentifierContext::RecordFieldDeclaration => {
                // The field's written name arrives after its type node —
                // the sink attaches it to the last entry (upstream fires
                // `handleIdentifier` under the record-field context, while
                // a missing name arrives via `handleNoName` instead).
                if let Some(site) = builder.capture.as_mut() {
                    site.record_field_name(name);
                }
            }
            _ => {}
        }
    }

    fn begin_type_variables(&mut self, _token: Token) {
        let builder = &mut self.builder;
        builder.type_group_depth += 1;
        // A nested `<>` group inside a bound (`class C<X extends T
        // Function<T extends num>(T)>`) must not clobber the enclosing
        // group's pending names/bounds — save them for `end_type_variables`
        // to restore. The outer state sits at depth > 1 only.
        if builder.type_group_depth > 1 {
            builder.type_var_saved.push(TypeVarFrame {
                group: std::mem::take(&mut builder.type_var_group),
                bounds: std::mem::take(&mut builder.type_var_bounds),
                ranges: std::mem::take(&mut builder.type_var_ranges),
                bound_ranges: std::mem::take(&mut builder.type_var_bound_ranges),
                variances: std::mem::take(&mut builder.type_var_variances),
            });
        } else {
            builder.type_param_count = 0;
            builder.type_var_group.clear();
            builder.type_var_bounds.clear();
            builder.type_var_ranges.clear();
            builder.type_var_bound_ranges.clear();
            builder.type_var_variances.clear();
        }
        builder.type_group_close = None;
        if let Some(site) = builder.capture.as_mut() {
            site.type_variables_begin();
        }
    }

    fn begin_type_variable(&mut self, token: Token) {
        let builder = &mut self.builder;
        if let Some((name, range)) = builder.capture_name(token) {
            // `duplicate_definition` compares type parameters per list
            // (`duplicate_definition_verifier.dart:124-135`); the unit-wide
            // name set keeps its first entry only. The scope behaves
            // pre-feature (`_` claims the `_` slot like any name): a
            // second `_` is wildcard-shaped — upstream `isWildcardVariable`
            // skips it before the scope lookup when the feature is on —
            // so its row parks in the wildcard log, emitted only when the
            // unit's language version lacks wildcards.
            if builder.type_var_group.contains(&name) {
                if builder.strings.resolve(name) == "_" {
                    builder.record_wildcard_duplicate(range);
                } else {
                    builder.record_duplicate(name, range, false);
                }
            } else {
                builder.type_var_group.push(name);
                // The bound latches at the variable's `end_type_variable`;
                // until then the slot carries the unbounded reading.
                builder.type_var_bounds.push(Ty::Dynamic);
                builder.type_var_ranges.push(range);
                builder.type_var_bound_ranges.push(None);
                // The modifier latches at the same event; until then the
                // slot carries the modifier-less (legacy covariant) reading.
                builder.type_var_variances.push(None);
            }
            builder
                .decls
                .or_insert_with(name, || TopDecl::bare(MicroKind::TypeParam));
            if builder.type_group_depth == 1 {
                builder.type_param_count += 1;
            }
            if let Some(site) = builder.capture.as_mut() {
                site.function_type_variable(name);
            }
        }
    }

    fn end_type_variable(
        &mut self,
        token: Token,
        index: usize,
        extends_or_super: Option<Token>,
        variance: Option<Token>,
    ) {
        let builder = &mut self.builder;
        let _ = index;
        // The variance modifier (`in`/`out`/`inout`) is the variable's own
        // fact — a modifier-less parameter keeps the legacy reading its
        // `begin_type_variable` slot was pushed with, and a variable with
        // no bound still carries its modifier (upstream `endTypeVariable`
        // writes `varianceKeyword` beside `bound` unconditionally). The
        // parser keeps the FIRST modifier's span of a repeated run
        // (`multiple_variance_modifiers` recovers the rest), so one write
        // per variable covers the written modifier.
        let variance = builder.variance_of(variance);
        // The group's slot for this variable — the same name-keyed row the
        // bound write below lands on, so a duplicated spelling's row keeps
        // its modifier paired with the bound it wrote.
        let slot = match builder.capture_name(token) {
            Some((name, _)) => builder.type_var_group.iter().rposition(|&n| n == name),
            None => None,
        };
        if let Some(at) = slot
            && at < builder.type_var_variances.len()
        {
            builder.type_var_variances[at] = variance;
        }
        // A bound re-parses immediately before this event (the group
        // completes in reverse declaration order, each bound rewinding to
        // its own `extends` — `type_args.rs`'s completion loop), so with a
        // bound written the armed pair is this variable's bound. The
        // armed pair is single-slot, but nothing else arms inside a type
        // variable (metadata fires no `handle_type`), and a return type
        // arms — and is consumed at its name event — before the group
        // opens, so the slot is intact for whoever completes last.
        // A variable without a bound keeps its `Dynamic` placeholder (the
        // no-`handle_type` arm fires `handle_no_type`, clearing the pair).
        if extends_or_super.is_none() {
            return;
        }
        let Some(at) = slot else {
            return;
        };
        if at < builder.type_var_bounds.len() {
            builder.type_var_bounds[at] = builder.take_armed();
        }
        if at < builder.type_var_bound_ranges.len() {
            builder.type_var_bound_ranges[at] = builder.armed_ty_range.take();
        }
    }

    fn end_type_variables(&mut self, _begin: Token, end: Token) {
        let builder = &mut self.builder;
        if builder.type_group_depth == 1 {
            builder.type_group_close = Some(builder.span_of(end));
            if !builder.attach_type_param_count(builder.span_of(end).offset) {
                // A container header: the count carries into the container's
                // `begin_*_declaration` open (official order — the type
                // variables parse before `beginClassDeclaration`).
                builder.header_type_params = builder.type_param_count;
            }
        }
        // The group's spellings in declaration order — the use-site
        // substitution face zips the written arguments against them. The
        // count's attach above consumed the buffer only for a pending
        // member; a typedef's group survives it, so the take lands here
        // (after the attach, matching the count's routing). The declaring
        // group closes before the right-hand side parses (the parameters
        // follow the name, the RHS follows `=`), so the FIRST depth-1
        // close seals the spellings — a function-type RHS with its own
        // `<...>` group (`typedef F22<T> = Function<A>(List<T> x)
        // Function(int x);`) closes a second depth-1 window whose
        // spellings must not overwrite the declaration's (the fold's
        // use-site substitution zips against these names).
        if builder.type_group_depth == 1
            && let Some(pending) = &mut builder.pending_typedef
            && pending.type_param_names.is_empty()
        {
            pending.type_param_names = std::mem::take(&mut builder.type_var_group);
            pending.type_param_bounds = std::mem::take(&mut builder.type_var_bounds);
            // An alias group never carries a variance modifier (the parser
            // passes `allowsVariance: false` for type aliases), so the
            // buffer drains as all-legacy with its siblings.
            builder.type_var_variances.clear();
        }
        if let Some(site) = builder.capture.as_mut() {
            site.type_variables_end();
        }
        builder.type_group_depth -= 1;
        // A nested `<>` group closes: hand the enclosing group's saved
        // state back — the inner `<T extends num>` inside `class C<X
        // extends T Function<T extends num>(T)>` consumed its own
        // `T`/`num` slot and now restores `X`'s (#3748).
        if builder.type_group_depth > 0
            && let Some(frame) = builder.type_var_saved.pop()
        {
            builder.type_var_group = frame.group;
            builder.type_var_bounds = frame.bounds;
            builder.type_var_ranges = frame.ranges;
            builder.type_var_bound_ranges = frame.bound_ranges;
            builder.type_var_variances = frame.variances;
        }
    }

    fn begin_fields(
        &mut self,
        _kind: DeclarationKind,
        augment_kw: Option<Token>,
        abstract_kw: Option<Token>,
        external_kw: Option<Token>,
        static_kw: Option<Token>,
        _covariant_kw: Option<Token>,
        _late_kw: Option<Token>,
        _var_final_or_const: Option<Token>,
        _last_consumed: Token,
    ) {
        let builder = &mut self.builder;
        // The star preceding the group latches here — it precedes the
        // group, not its first name, and every name the group declares
        // carries it (`@meta int a, b;` annotates both). The
        // top-level-variable branch never reads the latch, which is that
        // face's drop.
        builder.field_annotations = std::mem::take(&mut builder.pending_annotations);
        builder.field_static = Some(static_kw.is_some());
        builder.field_abstract = abstract_kw.is_some();
        builder.field_external = external_kw.is_some();
        // `const` is finality for the induced-accessor face too: a `const`
        // field's element is `isFinal` upstream (no `name=` setter ever
        // declares), so only `final`'s `late`-no-initializer exception reads
        // the narrower keyword below — `defines_setter` treats both as the
        // getter-only claim.
        builder.field_covariant = _covariant_kw.is_some();
        builder.field_final = _var_final_or_const
            .and_then(|t| builder.tokens.get(t.id as usize))
            .is_some_and(|tok| {
                let text = &builder.source[tok.byte_range()];
                text == "final" || text == "const"
            });
        builder.field_late = _late_kw.is_some();
        // The `const` keyword's own bit and span — upstream
        // `fieldFragment.isConst = node.fields.isConst` /
        // `topLevelVariableFragment.isConst = node.variables.isConst`
        // (element_builder.dart:1685/:2233): a real bit distinct from
        // `final` (the augmentation face's const checks read exactly it —
        // a `final` proxy would over-report `augments_constant_variable`).
        builder.field_const = _var_final_or_const
            .filter(|t| {
                builder
                    .tokens
                    .get(t.id as usize)
                    .is_some_and(|tok| &builder.source[tok.byte_range()] == "const")
            })
            .map(|t| builder.span_of(t));
        // A top-level `const` group opens the const-creation face's
        // capture window (member and local groups never latch it).
        builder.top_const_group = builder.containers.is_empty() && builder.field_const.is_some();
        builder.field_augment = augment_kw.map(|t| builder.span_of(t));
        builder.declaring_augment = augment_kw.is_some();
    }

    fn end_fields(
        &mut self,
        _kind: DeclarationKind,
        _abstract_kw: Option<Token>,
        _augment_kw: Option<Token>,
        _external_kw: Option<Token>,
        _static_kw: Option<Token>,
        _covariant_kw: Option<Token>,
        _late_kw: Option<Token>,
        _var_final_or_const: Option<Token>,
        _count: usize,
        _begin: Token,
        _end: Token,
    ) {
        let builder = &mut self.builder;
        builder.field_static = None;
        builder.field_group_ty = None;
        builder.field_group_ty_range = None;
        builder.armed_ty = None;
        builder.armed_tree = None;
        builder.field_abstract = false;
        builder.field_external = false;
        builder.field_final = false;
        builder.field_const = None;
        builder.field_covariant = false;
        builder.field_late = false;
        builder.field_augment = None;
        builder.declaring_augment = false;
        builder.top_const_group = false;
        // The group closed: its star latch clears with it, and anything a
        // closure initializer buffered (local-declaration metadata) binds
        // to nothing.
        builder.field_annotations.clear();
        builder.drop_pending_annotations();
    }

    fn end_top_level_fields(
        &mut self,
        _augment_kw: Option<Token>,
        _abstract_kw: Option<Token>,
        _external_kw: Option<Token>,
        _static_kw: Option<Token>,
        _covariant_kw: Option<Token>,
        _late_kw: Option<Token>,
        _var_final_or_const: Option<Token>,
        _count: usize,
        _begin: Token,
        _end: Token,
    ) {
        let builder = &mut self.builder;
        builder.field_static = None;
        builder.field_group_ty = None;
        builder.field_group_ty_range = None;
        builder.armed_ty = None;
        builder.armed_tree = None;
        builder.field_abstract = false;
        builder.field_external = false;
        builder.field_final = false;
        builder.field_const = None;
        builder.field_covariant = false;
        builder.field_late = false;
        builder.field_augment = None;
        builder.declaring_augment = false;
        builder.top_const_group = false;
        builder.field_annotations.clear();
        builder.drop_pending_annotations();
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_method(
        &mut self,
        _kind: DeclarationKind,
        augment_kw: Option<Token>,
        external_kw: Option<Token>,
        static_kw: Option<Token>,
        _covariant_kw: Option<Token>,
        _var_final_or_const: Option<Token>,
        get_or_set: Option<Token>,
        name: Token,
        _enclosing_declaration_name: Option<&str>,
    ) {
        let builder = &mut self.builder;
        let shape = builder
            .capture_name(name)
            .map(|(n, range)| (builder.member_shape(get_or_set, n), range))
            .map(|((spelling, kind), range)| (spelling, kind, range));
        // The star preceding the member belongs to it; body-local metadata
        // (locals, closures) pends after this claim and drops at the end.
        let annotations = std::mem::take(&mut builder.pending_annotations);
        builder.pending_member = Some(PendingMember {
            shape,
            is_static: static_kw.is_some(),
            is_external: external_kw.is_some(),
            has_body: false,
            type_params: 0,
            type_param_names: Vec::new(),
            type_param_bounds: Vec::new(),
            return_ty: Ty::UNKNOWN,
            formals: None,
            annotations,
        });
        builder.declaring_augment = augment_kw.is_some();
        if let (Some(kw), Some((spelling, range))) = (augment_kw, shape.map(|(s, _, r)| (s, r))) {
            let accessor = get_or_set.and_then(|t| builder.name_of(t));
            let kind = match accessor.map_or("", |id| builder.strings.resolve(id)) {
                "get" => AugKind::Getter,
                "set" => AugKind::Setter,
                _ => AugKind::Method,
            };
            let spelling_text = builder.strings.resolve(spelling);
            let display_name = builder
                .strings
                .intern(spelling_text.strip_suffix('=').unwrap_or(spelling_text));
            builder.pending_aug = Some(PendingAug {
                kind,
                name: spelling,
                display_name,
                name_range: range,
                augment_kw: builder.span_of(kw),
                container: builder
                    .containers
                    .last()
                    .and_then(|open| open.name)
                    .map(|(n, _)| n),
                is_static: static_kw.is_some(),
                type_params: Vec::new(),
                type_params_close: None,
                return_ty: None,
                return_ty_range: None,
                formals: Vec::new(),
                parens: None,
                group_open: None,
                const_kw: None,
                factory_kw: None,
                has_body: false,
                is_external: external_kw.is_some(),
                ctor_completion: false,
            });
        }
        builder.executable_header_done = false;
    }

    /// A block function body opened inside the pending member — the
    /// has-body mark (its absence at `end_method` is the abstract shape).
    /// A closure in a formal default fires this before any real body, which
    /// can only mislabel an abstract member concrete: the under-report
    /// direction.
    fn begin_block_function_body(&mut self, _token: Token) {
        if let Some(pending) = self.builder.pending_member.as_mut() {
            pending.has_body = true;
        }
        if let Some(pending) = self.builder.pending_top.as_mut() {
            pending.has_body = true;
        }
        if let Some(pending) = self.builder.pending_aug.as_mut() {
            pending.has_body = true;
        }
        if let Some(capture) = self.builder.ctor_open.as_mut() {
            capture.completion = true;
        }
    }

    fn handle_expression_function_body(&mut self, _arrow: Token, _end: Option<Token>) {
        if let Some(pending) = self.builder.pending_member.as_mut() {
            pending.has_body = true;
        }
        if let Some(pending) = self.builder.pending_top.as_mut() {
            pending.has_body = true;
        }
        if let Some(pending) = self.builder.pending_aug.as_mut() {
            pending.has_body = true;
        }
        if let Some(capture) = self.builder.ctor_open.as_mut() {
            capture.completion = true;
        }
    }

    /// A constructor initializer list (`: a = 1`) — the constructor-only
    /// completeness source (upstream `ConstructorFragmentImpl.isComplete`
    /// counts `initializers.isNotEmpty`).
    fn begin_initializers(&mut self, _token: Token) {
        if let Some(pending) = self.builder.pending_aug.as_mut() {
            pending.ctor_completion = true;
        }
        if let Some(capture) = self.builder.ctor_open.as_mut() {
            capture.completion = true;
        }
    }

    /// A redirecting factory body (`= Other;`) — the constructor-only
    /// completeness source (`isComplete` counts `redirectedConstructor`).
    fn begin_redirecting_factory_body(&mut self, _equals: Token) {
        if let Some(pending) = self.builder.pending_aug.as_mut() {
            pending.ctor_completion = true;
        }
        if let Some(capture) = self.builder.ctor_open.as_mut() {
            capture.completion = true;
        }
    }

    fn end_method(
        &mut self,
        _kind: DeclarationKind,
        _get_or_set: Option<Token>,
        _begin: Token,
        _begin_param: Token,
        _begin_initializers: Option<Token>,
        _end: Token,
    ) {
        let builder = &mut self.builder;
        // The augment capture drains before the pending member: its
        // type-parameter rows pair the executable's own group (already taken
        // into the pending member/top by the count attach) with the parallel
        // range buffers, which survive until here.
        if let Some(mut pending) = builder.pending_aug.take() {
            let (names, bounds) = builder
                .pending_member
                .as_ref()
                .map(|m| (m.type_param_names.clone(), m.type_param_bounds.clone()))
                .or_else(|| {
                    builder
                        .pending_top
                        .as_ref()
                        .map(|t| (t.type_param_names.clone(), t.type_param_bounds.clone()))
                })
                .unwrap_or_default();
            pending.type_params = builder.zip_type_var_rows(&names, &bounds);
            pending.type_params_close = builder.type_group_close;
            if pending.return_ty == Some(Ty::UNKNOWN) {
                pending.return_ty = None;
                pending.return_ty_range = None;
            }
            builder.augmentations.push(AugmentDecl {
                kind: pending.kind,
                name: pending.name,
                display_name: pending.display_name,
                name_range: pending.name_range,
                augment_kw: pending.augment_kw,
                container: pending.container,
                is_static: pending.is_static,
                is_final: false,
                modifiers: AugmentModifiers::default(),
                extends_kw: None,
                type_params: pending.type_params.into_boxed_slice(),
                type_params_close: pending.type_params_close,
                return_ty: pending.return_ty,
                return_ty_range: pending.return_ty_range,
                formals: pending.formals.into_boxed_slice(),
                parens: pending.parens,
                group_open: pending.group_open,
                const_kw: None,
                factory_kw: None,
                // `external || nonEmptyBody` — the executable completeness
                // bit (`MethodFragmentImpl.isComplete`).
                is_complete: pending.is_external || pending.has_body,
            });
        }
        if let Some(pending) = builder.pending_member.take()
            && let Some((name, kind, range)) = pending.shape
        {
            let formals = pending.formals.as_deref();
            builder.drain_arity(name, kind, range, formals);
            let mut minus_split_exempt = false;
            if let Some(open) = builder.containers.last_mut() {
                let entry = MemberEntry {
                    kind,
                    // The member's own `augment` keyword (`begin_method`
                    // latched it; the flag is this member's until the reset
                    // below) — the fragment identity the fold and the merged
                    // duplicate replay read.
                    is_augment: builder.declaring_augment,
                    is_static: pending.is_static,
                    // A body-less non-external method/getter/setter is the
                    // abstract shape (`void m();`); the `abstract` fields'
                    // bit latched at `begin_fields`.
                    is_abstract: !pending.has_body && !pending.is_external,
                    is_external: pending.is_external,
                    is_final: false,
                    is_const: false,
                    // Executables carry no `covariant` member flag — their
                    // parameter marks ride `Formal::covariant`.
                    covariant: false,
                    type_params: pending.type_params,
                    type_param_names: pending.type_param_names.into_boxed_slice(),
                    type_param_bounds: pending.type_param_bounds.into_boxed_slice(),
                    var_ty: Ty::UNKNOWN,
                    return_ty: pending.return_ty,
                    formals: pending.formals,
                    annotations: pending.annotations.into_boxed_slice(),
                    name_range: range,
                };
                match open.members.entry(name) {
                    Entry::Vacant(slot) => {
                        slot.insert(entry);
                    }
                    // Keep-first; the duplicate-scope claim below is the
                    // collision surface. The `unary -`/`binary -` pair is
                    // exempt from it: Dart keeps the two signatures as
                    // distinct members (0 vs 1 positional formals), so an
                    // `operator -()` beside `operator -(o)` is not a
                    // redeclaration (the oracle's `operator_minus` count
                    // table already reflects the split — the pair only
                    // duplicates a same-arity `-`). The exemption reads
                    // the KEPT entry's arity, so it needs the occupied
                    // row.
                    Entry::Occupied(existing) => {
                        let arity = |e: &MemberEntry| {
                            e.formals.as_ref().map_or(u16::MAX, |f| {
                                u16::try_from(f.positional.len() + f.named.len())
                                    .unwrap_or(u16::MAX)
                            })
                        };
                        let is_minus_split = builder.strings.resolve(name) == "-"
                            && existing.kind == MemberKind::Method
                            && entry.kind == MemberKind::Method
                            && arity(existing) != arity(&entry);
                        if is_minus_split {
                            minus_split_exempt = true;
                        }
                    }
                }
                // The member-scope claim the executable's accessor face
                // makes (upstream `_checkDuplicateIdentifier` keys a setter
                // by its bare lexeme and merges a lone getter/setter pair;
                // methods and operators claim `OTHER`). A same-name claim
                // in the other staticness scope is `conflicting_static_
                // and_instance`'s business — separate scopes like the
                // oracle's. An augment member neither checks nor claims.
                if !builder.declaring_augment && !minus_split_exempt {
                    let claim = match kind {
                        MemberKind::Getter => DUP_GETTER,
                        MemberKind::Setter => DUP_SETTER,
                        _ => DUP_OTHER,
                    };
                    // The scope keys the BARE lexeme — the written setter
                    // `foo` claims `foo`, not the `foo=` map spelling.
                    let bare = if kind == MemberKind::Setter {
                        let text = builder.strings.resolve(name);
                        builder
                            .strings
                            .intern(text.strip_suffix('=').unwrap_or(text))
                    } else {
                        name
                    };
                    builder.member_dup_claim(bare, pending.is_static, claim, range);
                }
            }
        }
        // Anything buffered inside the body (local-declaration metadata)
        // binds to no member — drop it with the executable.
        builder.drop_pending_annotations();
        builder.declaring_augment = false;
        builder.executable_header_done = false;
    }

    fn begin_top_level_method(
        &mut self,
        _last_consumed: Token,
        augment: Option<Token>,
        external: Option<Token>,
    ) {
        let builder = &mut self.builder;
        // The star preceding the function belongs to it — the same claim
        // `begin_method` makes for a member: body-local metadata pends
        // after this take and drops at the end, never joining the
        // declaration's own row.
        let annotations = std::mem::take(&mut builder.pending_annotations);
        builder.pending_top = Some(PendingTop {
            name: None,
            type_params: 0,
            type_param_names: Vec::new(),
            type_param_bounds: Vec::new(),
            return_ty: Ty::UNKNOWN,
            formals: None,
            is_external: external.is_some(),
            has_body: false,
            annotations,
        });
        builder.declaring_augment = augment.is_some();
        if let Some(kw) = augment {
            builder.pending_aug = Some(PendingAug {
                kind: AugKind::Function,
                name: builder.strings.intern(""),
                display_name: builder.strings.intern(""),
                name_range: SourceRange {
                    offset: 0,
                    length: 0,
                },
                augment_kw: builder.span_of(kw),
                container: None,
                is_static: false,
                type_params: Vec::new(),
                type_params_close: None,
                return_ty: None,
                return_ty_range: None,
                formals: Vec::new(),
                parens: None,
                group_open: None,
                const_kw: None,
                factory_kw: None,
                has_body: false,
                is_external: external.is_some(),
                ctor_completion: false,
            });
        }
        builder.executable_header_done = false;
    }

    fn end_top_level_method(&mut self, _begin: Token, get_or_set: Option<Token>, _end: Token) {
        let builder = &mut self.builder;
        // Anything buffered inside the body (local-declaration metadata)
        // binds to no container — drop it with the executable.
        builder.drop_pending_annotations();
        if let Some(pending) = builder.pending_top.take()
            && let Some((name, range)) = pending.name
        {
            let spelling = if get_or_set.is_some() {
                // Setter or getter: setters live under `name=`; getters keep
                // the plain name (both tagged topLevelFn — the adjudicated
                // set has no finer top-level tag).
                match get_or_set.and_then(|t| {
                    builder
                        .tokens
                        .get(t.id as usize)
                        .map(|tok| &builder.source[tok.byte_range()])
                }) {
                    Some("set") => builder.setter_spelling(name),
                    _ => name,
                }
            } else {
                name
            };
            let setter = get_or_set.is_some_and(|t| {
                builder
                    .tokens
                    .get(t.id as usize)
                    .is_some_and(|tok| &builder.source[tok.byte_range()] == "set")
            });
            let kind = if setter {
                MemberKind::Setter
            } else {
                MemberKind::Method
            };
            builder.drain_arity(spelling, kind, range, pending.formals.as_deref());
            // The intro-kind row every INTRODUCTORY top-level executable
            // contributes (the augmentation target lookup resolves the
            // exact accessor face through it); an augment chains through
            // its AugmentDecl row instead.
            let aug_kind = if setter {
                AugKind::Setter
            } else if get_or_set.is_some() {
                AugKind::Getter
            } else {
                AugKind::Function
            };
            if !builder.declaring_augment {
                builder.decl_kinds.push(AugTarget {
                    container: None,
                    name: spelling,
                    kind: aug_kind,
                    is_final: false,
                    is_mixin_application: false,
                    is_const: false,
                    is_factory: false,
                    // `external || nonEmptyBody` — the executable
                    // completeness bit (`MethodFragmentImpl.isComplete`).
                    // Under the augmentations experiment a bodiless
                    // introductory spelling (`void foo();`) parses and is
                    // incomplete: the augmentation legitimately supplies the
                    // body and `declaration_already_complete` must not fire.
                    is_complete: pending.is_external || pending.has_body,
                    head_range: None,
                    name_range: range,
                });
            }
            if let Some(mut augment) = builder.pending_aug.take() {
                // `pending` was taken above — its vectors still hold the
                // just-collected type parameters until they move into
                // `TopDecl` below; read them directly (the drained
                // `pending_top` slot is always `None` here).
                augment.type_params = builder
                    .zip_type_var_rows(&pending.type_param_names, &pending.type_param_bounds);
                augment.type_params_close = builder.type_group_close;
                augment.name = spelling;
                let spelling_text = builder.strings.resolve(spelling);
                augment.display_name = builder
                    .strings
                    .intern(spelling_text.strip_suffix('=').unwrap_or(spelling_text));
                augment.name_range = range;
                augment.kind = aug_kind;
                let unknown = augment.return_ty == Some(Ty::UNKNOWN);
                if unknown {
                    // No accessor keyword face here: an omitted return type
                    // stays `None` (the mismatch check compares explicit
                    // spellings only).
                    augment.return_ty = None;
                    augment.return_ty_range = None;
                }
                builder.augmentations.push(AugmentDecl {
                    kind: augment.kind,
                    name: augment.name,
                    display_name: augment.display_name,
                    name_range: augment.name_range,
                    augment_kw: augment.augment_kw,
                    container: None,
                    is_static: false,
                    is_final: false,
                    modifiers: AugmentModifiers::default(),
                    extends_kw: None,
                    type_params: augment.type_params.into_boxed_slice(),
                    type_params_close: augment.type_params_close,
                    return_ty: augment.return_ty,
                    return_ty_range: augment.return_ty_range,
                    formals: augment.formals.into_boxed_slice(),
                    parens: augment.parens,
                    group_open: augment.group_open,
                    const_kw: None,
                    factory_kw: None,
                    is_complete: augment.is_external || augment.has_body,
                });
            }
            let _ = builder.declare_top(
                spelling,
                range,
                TopDecl {
                    kind: MicroKind::TopLevelFn,
                    type_params: pending.type_params,
                    type_param_names: pending.type_param_names.into_boxed_slice(),
                    type_param_bounds: pending.type_param_bounds.into_boxed_slice(),
                    var_ty: Ty::UNKNOWN,
                    return_ty: pending.return_ty,
                    formals: pending.formals,
                    annotations: pending.annotations.into_boxed_slice(),
                },
                // A getter joins the oracle's `library.getters` tier with
                // the variables' induced accessors; a function claims with
                // `topLevelFunctions`, four tiers later. A `name=` spelling
                // never reaches the tier arm (the setter map is upstream's
                // separate surface), so the setter's value is inert.
                if !setter && get_or_set.is_some() {
                    TIER_ACCESSOR
                } else {
                    TIER_FUNCTION
                },
            );
            // The setter-scope claim `definedSetters` sees (a getter or
            // method claims only `decls`). `set f` reports its own
            // duplicate through `top_setters` — `decls` stays the model
            // face only for `=` spellings.
            if setter {
                builder.declare_top_setter(spelling, range);
            }
        }
        builder.declaring_augment = false;
        builder.executable_header_done = false;
    }

    fn begin_typedef(&mut self, _token: Token) {
        let builder = &mut self.builder;
        // The star preceding the alias belongs to it — claimed like the
        // top-level executable's own star so a body-local star never joins.
        let annotations = std::mem::take(&mut builder.pending_annotations);
        builder.pending_typedef = Some(PendingTypedef {
            name: None,
            type_params: 0,
            type_param_names: Vec::new(),
            type_param_bounds: Vec::new(),
            return_ty: Ty::UNKNOWN,
            formals: None,
            annotations,
        });
        // The typedef opens a fresh declaration header: a preceding
        // declaration's (or a previous typedef RHS's) closed formal list
        // left this latched, which would route the typedef's own `<T>`
        // count to `header_type_params` instead of the pending typedef —
        // `typedef A = …; typedef B<T> = …;` then reported `B` declaring 0
        // type parameters at every `B<x>` use.
        builder.executable_header_done = false;
    }

    /// A factory declaration is a constructor declaration for the
    /// constructor-set faces: it kills the implicit default the same way
    /// (`class G { factory H() ... }` leaves `G()` undefined — the oracle's
    /// `new_with_undefined_constructor_default`). The name event captures
    /// the unnamed/named shape; `end_factory` settles the capture.
    fn begin_factory(
        &mut self,
        _kind: DeclarationKind,
        _last_consumed: Token,
        augment_kw: Option<Token>,
        external_kw: Option<Token>,
        const_keyword: Option<Token>,
    ) {
        let builder = &mut self.builder;
        builder.pending_ctor_external = external_kw.is_some();
        // A factory's star is the declaration's own — same claim as
        // `begin_constructor` (the factory's use-face joins the
        // `ctor_annotations` side-map under its formal-table key).
        builder.pending_ctor_annotations = std::mem::take(&mut builder.pending_annotations);
        let factory_is_const = const_keyword.is_some();
        if let Some(open) = builder.containers.last_mut() {
            open.ctor_declared += 1;
            open.ctor_const |= factory_is_const;
        }
        builder.pending_ctor_const = Some(factory_is_const);
        // The factory's own parameter group joins the constructor formal
        // table under the same lookup spelling a body constructor uses
        // (the class name — the unnamed face's key — rewritten to the
        // `.name` selector at the continuation event): a redirecting
        // factory's written formals are the invocation's checked
        // parameters (`factory $Result.data(ValueT state) = $ResultData;`
        // answers `$Result.data(x)`'s argument checks).
        if let Some(open) = builder.containers.last()
            && let Some((name, _)) = open.name
        {
            builder.pending_ctor_formals = Some((name, None));
        }
        builder.factory_ctor_open = true;
        builder.factory_ctor_head = None;
        let factory_kw = builder
            .tokens
            .get(_last_consumed.id as usize)
            .filter(|t| &builder.source[t.byte_range()] == "factory")
            // The ASCII literal matched above: byte length == UTF-16 length.
            .map(|t| SourceRange {
                offset: t.utf16_offset,
                length: t.byte_len,
            });
        builder.factory_kw_range = factory_kw;
        builder.declaring_augment = augment_kw.is_some();
        if let Some(kw) = augment_kw
            && let Some(open) = builder.containers.last()
            && let Some((container, _)) = open.name
        {
            builder.pending_aug = Some(PendingAug {
                kind: AugKind::Constructor,
                name: container,
                display_name: container,
                name_range: open.name.map_or(
                    SourceRange {
                        offset: 0,
                        length: 0,
                    },
                    |(_, r)| r,
                ),
                augment_kw: builder.span_of(kw),
                container: Some(container),
                is_static: false,
                type_params: Vec::new(),
                type_params_close: None,
                return_ty: None,
                return_ty_range: None,
                formals: Vec::new(),
                parens: None,
                group_open: None,
                const_kw: const_keyword.map(|t| builder.span_of(t)),
                factory_kw,
                has_body: false,
                is_external: external_kw.is_some(),
                ctor_completion: false,
            });
        }
    }

    fn end_factory(&mut self, _kind: DeclarationKind, _begin: Token, _factory: Token, _end: Token) {
        let builder = &mut self.builder;
        builder.factory_ctor_open = false;
        // A bare `factory()` head (primary-constructor syntax) fires no name
        // event: it declares the unnamed face.
        let capture = builder.ctor_open.take().or(Some(CtorCapture {
            named: Vec::new(),
            has_unnamed: true,
            completion: false,
        }));
        let mut capture_named: Vec<StringId> = Vec::new();
        let mut factory_complete = false;
        if let Some(capture) = capture
            && let Some(open) = builder.containers.last_mut()
        {
            let mut named = capture.named;
            if named.is_empty()
                && !capture.has_unnamed
                && let Some(head) = builder.factory_ctor_head.take()
            {
                // `factory H()` — the mismatched selector is itself the
                // constructor's spelling (`G.H()` is callable). A
                // continuation already registered its own selector, so the
                // head fallback only fires on the undotted shape.
                named.push(head);
                // The formal table's key follows the same selector.
                if let Some((key, _)) = &mut builder.pending_ctor_formals {
                    *key = head;
                }
            }
            let capture_unnamed = capture.has_unnamed;
            factory_complete =
                capture.completion || std::mem::take(&mut builder.pending_ctor_external);
            for name in &named {
                if !open.ctor_named.contains(name) {
                    open.ctor_named.push(*name);
                }
            }
            capture_named = named;
            open.ctor_has_unnamed |= capture_unnamed;
        }
        // The factory's target-kind rows: `factory` faces the augment
        // modifier check against the per-selector row. Introductory faces
        // only — an augment chains through its AugmentDecl row.
        let factory_const = builder.pending_ctor_const.take().unwrap_or(false);
        if !builder.declaring_augment
            && let Some((container, _)) = builder.containers.last().and_then(|open| open.name)
        {
            // The head's `errorRange` anchor, computed once per ctor head
            // from the open's `factory` keyword.
            let head = builder
                .factory_kw_range
                .take()
                .and_then(|kw| ctor_head_range(builder.source, builder.strings, kw, container));
            let push = |builder: &mut Builder<'_, '_>, name: StringId| {
                builder.decl_kinds.push(AugTarget {
                    container: Some(container),
                    name,
                    kind: AugKind::Constructor,
                    is_final: false,
                    is_mixin_application: false,
                    is_const: factory_const,
                    is_factory: true,
                    is_complete: factory_complete,
                    head_range: head,
                    // Constructor rows anchor at `head_range`; the
                    // completeness walks never read this slot.
                    name_range: AugTarget::MISSING_NAME_RANGE,
                });
            };
            if capture_named.is_empty() {
                push(builder, container);
            }
            for selector in &capture_named {
                push(builder, *selector);
            }
        }
        let augment_selector = if capture_named.is_empty() {
            builder
                .containers
                .last()
                .and_then(|open| open.name)
                .map(|(n, _)| n)
        } else {
            capture_named.first().copied()
        };
        if let Some(mut augment) = builder.pending_aug.take() {
            if let Some(selector) = augment_selector {
                augment.name = selector;
                augment.display_name = selector;
            }
            builder.augmentations.push(AugmentDecl {
                kind: AugKind::Constructor,
                name: augment.name,
                display_name: augment.display_name,
                name_range: augment.name_range,
                augment_kw: augment.augment_kw,
                container: augment.container,
                is_static: false,
                is_final: false,
                modifiers: AugmentModifiers::default(),
                extends_kw: None,
                type_params: Box::new([]),
                type_params_close: None,
                return_ty: None,
                return_ty_range: None,
                formals: augment.formals.into_boxed_slice(),
                parens: augment.parens,
                group_open: augment.group_open,
                const_kw: augment.const_kw,
                factory_kw: augment.factory_kw,
                // `external || nonEmptyBody || initializers/redirects/
                // initializing formals` (`ConstructorFragmentImpl.isComplete`).
                is_complete: augment.is_external || augment.has_body || augment.ctor_completion,
            });
        }
        let declaring_augment_factory = builder.declaring_augment;
        builder.declaring_augment = false;
        // The captured formal table joins the container's FACTORY formals
        // (the separate lane: the plain ctor table's other consumers —
        // the closure-formal solver's substitution chains especially —
        // keep the under-report; only the argument-check pairing reads
        // this one). An `augment` factory's formals are the augmentation
        // face's, not the introductory declaration's — same guard as the
        // generative arm.
        if !declaring_augment_factory
            && let Some((key, formals)) = builder.pending_ctor_formals.take()
            && let Some(open) = builder.containers.last_mut()
        {
            if let Some(formals) = formals {
                open.factory_formals.insert(key, formals);
            }
            // The factory's star joins the same side-map under its own
            // lookup spelling (the factory-creation face's constructor key).
            if !builder.pending_ctor_annotations.is_empty()
                && let Some((container, _)) = open.name
            {
                builder
                    .ctor_annotations
                    .or_insert_with(container, NameMapBuilder::default)
                    .insert(
                        key,
                        std::mem::take(&mut builder.pending_ctor_annotations).into_boxed_slice(),
                    );
            }
        }
        builder.pending_ctor_annotations.clear();
        builder.factory_ctor_head = None;
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_constructor(
        &mut self,
        _kind: DeclarationKind,
        augment_kw: Option<Token>,
        _external_kw: Option<Token>,
        _static_kw: Option<Token>,
        _covariant_kw: Option<Token>,
        var_final_or_const: Option<Token>,
        _get_or_set: Option<Token>,
        new_kw: Option<Token>,
        _name: Token,
        _enclosing_declaration_name: Option<&str>,
    ) {
        let builder = &mut self.builder;
        // The star preceding the constructor belongs to it (the
        // `deprecated_member_use` face's named-constructor arm reads it
        // off the `ctor_annotations` side-map — the model keeps no
        // constructor MemberEntry row, so the star joins beside the
        // container). Claim it like `begin_method`'s own take; a
        // body-local star pends after this and drops at the end.
        builder.pending_ctor_annotations = std::mem::take(&mut builder.pending_annotations);
        // The unnamed shape is the constructor's declared name matching the
        // enclosing class (`A()` — or the head recovered); a mismatched
        // factory selector (`class G { factory H() ... }`) declares a NAMED
        // constructor and kills the implicit default (the oracle reports
        // `new_with_undefined_constructor_default` on `G()`). `A.named`
        // heads still match (the head token is the class name) — the
        // continuation below rewrites them to the selector.
        let head_key = builder.capture_name(_name).map(|(key, _)| key);
        // The reserved `new` head (`class C { new(); }`) is the unnamed
        // constructor spelled with its own keyword — the declared name is
        // the class itself, and the head token carries no name (the parser
        // advances past `new`, leaving the `(` as the name slot).
        // A `new <name>` head (`const new q(...)`, or the `new.q` recovery)
        // names the constructor `q`: only a bare `new` or the class's own
        // name declares the unnamed face.
        let names_enclosing = |key: StringId| {
            _enclosing_declaration_name
                .is_some_and(|enclosing| builder.strings.resolve(key) == enclosing)
        };
        let new_head_selector = new_kw.and(head_key).filter(|&key| {
            let text = builder.strings.resolve(key);
            text != "new"
                && text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_' || c == '$')
                && !names_enclosing(key)
        });
        let declared_unnamed = new_head_selector.is_none()
            && (new_kw.is_some() || head_key.is_some_and(names_enclosing));
        // `A()` (or the head recovered): the unnamed shape until a
        // `A.named` continuation says otherwise. The formal table's key is
        // the head token's name — the class name, which is exactly the
        // unnamed face's lookup spelling (`A()` creation rows carry it);
        // the continuation rewrites it to the selector. A `new` head keys
        // the table on the enclosing class's name for the same reason.
        builder.ctor_open = Some(CtorCapture {
            named: new_head_selector.into_iter().collect(),
            has_unnamed: declared_unnamed,
            completion: false,
        });
        builder.pending_ctor_formals = match (head_key, new_kw) {
            (Some(key), Some(_)) if new_head_selector.is_some() => Some((key, None)),
            (Some(key), Some(_)) => {
                let key = builder
                    .containers
                    .last()
                    .and_then(|open| open.name)
                    .map_or(key, |(name, _)| name);
                Some((key, None))
            }
            (Some(key), None) => Some((key, None)),
            (None, Some(_)) => builder
                .containers
                .last()
                .and_then(|open| open.name)
                .map(|(name, _)| (name, None)),
            (None, None) => None,
        };
        // Every declared constructor kills the close's "none at all" fold —
        // including a mismatched-name factory registering no selector.
        let is_const = var_final_or_const
            .and_then(|token| builder.tokens.get(token.id as usize))
            .is_some_and(|t| &builder.source[t.byte_range()] == "const");
        if let Some(open) = builder.containers.last_mut() {
            open.ctor_declared += 1;
            open.ctor_const |= is_const;
        }
        builder.pending_ctor_const = Some(is_const);
        builder.declaring_augment = augment_kw.is_some();
        if let Some(kw) = augment_kw
            && let Some(open) = builder.containers.last()
            && let Some((container, _)) = open.name
        {
            builder.pending_aug = Some(PendingAug {
                kind: AugKind::Constructor,
                name: container,
                display_name: container,
                name_range: open.name.map_or(
                    SourceRange {
                        offset: 0,
                        length: 0,
                    },
                    |(_, r)| r,
                ),
                augment_kw: builder.span_of(kw),
                container: Some(container),
                is_static: false,
                type_params: Vec::new(),
                type_params_close: None,
                return_ty: None,
                return_ty_range: None,
                formals: Vec::new(),
                parens: None,
                group_open: None,
                const_kw: is_const.then(|| builder.span_of(var_final_or_const.expect("is_const"))),
                factory_kw: None,
                has_body: false,
                is_external: _external_kw.is_some(),
                ctor_completion: false,
            });
        }
    }

    fn end_constructor(
        &mut self,
        _kind: DeclarationKind,
        _begin: Token,
        _new_kw: Option<Token>,
        _begin_param: Token,
        _begin_initializers: Option<Token>,
        _end: Token,
    ) {
        let builder = &mut self.builder;
        let mut ctor_selectors: Vec<StringId> = Vec::new();
        let mut ctor_unnamed = false;
        let mut ctor_const = false;
        let mut ctor_complete = false;
        if let Some(capture) = builder.ctor_open.take()
            && let Some(open) = builder.containers.last_mut()
        {
            ctor_const = builder.pending_ctor_const.take().unwrap_or(false);
            ctor_unnamed = capture.has_unnamed;
            ctor_complete = capture.completion;
            for name in &capture.named {
                if !open.ctor_named.contains(name) {
                    open.ctor_named.push(*name);
                }
            }
            ctor_selectors = capture.named;
            // The unnamed face stands when ANY declared constructor is
            // unnamed (`E(); E.named();` keeps `E()`); a named-only
            // declaration drops it. The no-declared-constructor case folds
            // into the close (`ctor_named` stays empty there), which reads
            // the implicit default.
            open.ctor_has_unnamed |= ctor_unnamed;
        }
        // The constructor's target-kind rows: the per-selector const/factory
        // faces the augment modifier check compares against. Introductory
        // faces only — an augment chains through its AugmentDecl row.
        if !builder.declaring_augment
            && let Some((container, _)) = builder.containers.last().and_then(|open| open.name)
        {
            let push = |builder: &mut Builder<'_, '_>, name: StringId| {
                builder.decl_kinds.push(AugTarget {
                    container: Some(container),
                    name,
                    kind: AugKind::Constructor,
                    is_final: false,
                    is_mixin_application: false,
                    is_const: ctor_const,
                    is_factory: false,
                    is_complete: ctor_complete,
                    head_range: None,
                    // Constructor rows anchor at `head_range`; the
                    // completeness walks never read this slot.
                    name_range: AugTarget::MISSING_NAME_RANGE,
                });
            };
            if ctor_selectors.is_empty() && ctor_unnamed {
                push(builder, container);
            }
            for selector in &ctor_selectors {
                push(builder, *selector);
            }
        }
        let augment_selector = if ctor_selectors.is_empty() {
            builder
                .containers
                .last()
                .and_then(|open| open.name)
                .map(|(n, _)| n)
        } else {
            ctor_selectors.first().copied()
        };
        if let Some(mut augment) = builder.pending_aug.take() {
            if let Some(selector) = augment_selector {
                augment.name = selector;
                augment.display_name = selector;
            }
            builder.augmentations.push(AugmentDecl {
                kind: AugKind::Constructor,
                name: augment.name,
                display_name: augment.display_name,
                name_range: augment.name_range,
                augment_kw: augment.augment_kw,
                container: augment.container,
                is_static: false,
                is_final: false,
                modifiers: AugmentModifiers::default(),
                extends_kw: None,
                type_params: Box::new([]),
                type_params_close: None,
                return_ty: None,
                return_ty_range: None,
                formals: augment.formals.into_boxed_slice(),
                parens: augment.parens,
                group_open: augment.group_open,
                const_kw: augment.const_kw,
                factory_kw: augment.factory_kw,
                // `external || nonEmptyBody || initializers/redirects/
                // initializing formals` (`ConstructorFragmentImpl.isComplete`).
                is_complete: augment.is_external || augment.has_body || augment.ctor_completion,
            });
        }
        let declaring_augment_ctor = builder.declaring_augment;
        builder.declaring_augment = false;
        // The captured formal table joins the container's constructor
        // formals under its lookup spelling (a redirecting or body-less
        // shape with no group simply carries nothing). An `augment`
        // constructor's formals are the augmentation face's, not the
        // introductory declaration's: inserting them would overwrite the
        // intro's own table (the argument-check pairing reads the intro's
        // shape, never the augment's).
        if !declaring_augment_ctor
            && let Some((key, formals)) = builder.pending_ctor_formals.take()
            && let Some(open) = builder.containers.last_mut()
        {
            if let Some(formals) = formals {
                open.ctor_formals.insert(key, formals);
            }
            // The constructor's own star joins the side-map under the SAME
            // lookup spelling its formal table sealed on (`A.named` reads
            // the selector; `A()`/`A.new` the class name — the formal
            // table's key rewrite in `note_constructor_continuation` is
            // exactly the key this star takes).
            if !builder.pending_ctor_annotations.is_empty()
                && let Some((container, _)) = open.name
            {
                builder
                    .ctor_annotations
                    .or_insert_with(container, NameMapBuilder::default)
                    .insert(
                        key,
                        std::mem::take(&mut builder.pending_ctor_annotations).into_boxed_slice(),
                    );
            }
        }
        // Anything buffered inside the body or the parameter list
        // (local-declaration and parameter metadata) binds to no modeled
        // row — drop it with the constructor.
        builder.pending_ctor_annotations.clear();
        builder.drop_pending_annotations();
    }

    fn begin_primary_constructor(&mut self, _begin: Token) {
        let builder = &mut self.builder;
        builder.drop_pending_annotations();
        // The header's formal group binds to this constructor: key the
        // table by the enclosing class's name (the unnamed face's lookup
        // spelling); a `.name` selector rewrites the key at the close, the
        // same rewrite the `A.named` body-constructor continuation does.
        if let Some(open) = builder.containers.last()
            && let Some((name, _)) = open.name
        {
            builder.pending_ctor_formals = Some((name, None));
        }
    }

    fn end_primary_constructor(
        &mut self,
        _kind: DeclarationKind,
        _begin: Token,
        _end: Token,
        const_keyword: Option<Token>,
        _has_constructor_name: bool,
        name: Option<Token>,
    ) {
        let builder = &mut self.builder;
        let selector = name.and_then(|token| builder.capture_name(token).map(|(key, _)| key));
        // A `.new` head names the UNNAMED constructor (`class C.new()`
        // keeps `C()` callable — `note_constructor_continuation`'s rule for
        // the body-constructor face applies to the primary head too): it
        // registers no named selector, and the formal table keeps the
        // class-name key its `C(...)` creations look up under.
        let named_selector = selector.filter(|s| builder.strings.resolve(*s) != "new");
        // The primary constructor's target-kind row: upstream seals every
        // primary constructor fragment as a complete origin declaration
        // (`isPrimary`/`isComplete`, upstream Dart SDK source,
        // pkg/analyzer/lib/src/summary2/element_builder.dart
        // `visitPrimaryConstructorDeclaration`) — the row an `augment C()`
        // head resolves its chain against. The one primary that is itself
        // an augmentation — an `augment extension type` head's
        // representation constructor (`parent is ExtensionTypeDeclaration &&
        // parent.augmentKeyword != null`) — chains through the augment face
        // instead and pushes no target, the same intro-only rule the
        // body-constructor arms follow.
        let primary_is_augmentation = builder.containers.last().is_some_and(|open| {
            open.kind == ContainerKind::ExtensionType && open.augment_kw.is_some()
        });
        if !primary_is_augmentation
            && let Some((container, _)) = builder.containers.last().and_then(|open| open.name)
        {
            builder.decl_kinds.push(AugTarget {
                container: Some(container),
                // The unnamed face — and a `.new` head, which
                // `named_selector` already folded away — keys under the
                // container's own name, the lookup spelling the augment
                // face (`Space::StaticMember`) and the formal table share.
                name: named_selector.unwrap_or(container),
                kind: AugKind::Constructor,
                is_final: false,
                is_mixin_application: false,
                // `constKeyword != null || parent is EnumDeclaration` — an
                // enum's primary constructor is implicitly const.
                is_const: const_keyword.is_some()
                    || builder
                        .containers
                        .last()
                        .is_some_and(|open| open.kind == ContainerKind::Enum),
                is_factory: false,
                // A primary is always complete.
                is_complete: true,
                head_range: None,
                name_range: AugTarget::MISSING_NAME_RANGE,
            });
        }
        if let Some(open) = builder.containers.last_mut() {
            open.ctor_declared += 1;
            open.ctor_const |= const_keyword.is_some();
            match named_selector {
                Some(selector) => {
                    if !open.ctor_named.contains(&selector) {
                        open.ctor_named.push(selector);
                    }
                }
                // The selector-less header IS the unnamed constructor
                // (`class C(int x);` answers `C(...)` creations) — the
                // `.new` head lands here through the `named_selector`
                // filter above.
                None => open.ctor_has_unnamed = true,
            }
            if let Some((key, formals)) = builder.pending_ctor_formals.take()
                && let Some(formals) = formals
            {
                open.ctor_formals
                    .insert(named_selector.unwrap_or(key), formals);
            }
        }
    }

    fn end_typedef(
        &mut self,
        augment: Option<Token>,
        _typedef: Token,
        equals: Option<Token>,
        _end: Token,
    ) {
        let builder = &mut self.builder;
        // A type alias can never be augmented: the parser reports the shape
        // outright (`parser_impl.dart:1453` reports `typedefAugmentation` at
        // the `augment` keyword) and keeps parsing the alias — no
        // augmentation capture joins the verifier's chain, and the
        // duplicate check skips it (below).
        if let Some(pending) = builder.pending_typedef.take()
            && let Some((name, range)) = pending.name
        {
            // The alias's right-hand type is the still-armed annotation: the
            // RHS parses after the name and completes before this event, so
            // `take_armed` answers it (modern `=` form only — the old-style
            // function-typed spelling carries its shape in no single armed
            // annotation). A parameterized alias captures
            // its RHS in the same written shape — the parameter spellings
            // ride as bare `Ty::Named` leaves — and the substitution faces
            // apply the use-site written arguments at the read sites (the
            // snapshot chase in `crate::resolved_ops`, the diagnosing fold's
            // alias substitution). The diagnoser's alias fold resolves uses
            // through this type.
            let var_ty = match equals {
                Some(_) => builder.take_armed(),
                None => {
                    // The old-style function-typed spelling (`typedef fx(x,
                    // );`, no `=`): the alias's right-hand face is the
                    // synthesized function type — the head's latched return
                    // type over the depth-0 formal list, the same first-class
                    // `Ty::Function` the modern `= R Function(...)` arm
                    // interns. An omitted annotation reads `dynamic` here
                    // (the analyzer element's face for every unwritten
                    // column — `typedef fx(x)` is `dynamic
                    // Function(dynamic)`), not the executable capture's
                    // `Unknown`: the RHS is a TYPE, and its consumers (the
                    // alias fold's verdict asks, the resolved snapshot's
                    // `typedef_shapes`) must see the official leaves. A
                    // GENERIC old-style alias (`typedef int f1<T>([T? c]);`)
                    // synthesizes the same written shape — the parameter
                    // spellings ride as bare `Ty::Named` leaves exactly
                    // like a parameterized `=` alias's captured RHS — so
                    // the diagnosing fold's use-site substitution
                    // (`instantiate_alias`) answers `f1<int>` whole. No
                    // captured formal list (recovery never ran the group)
                    // stays `Unknown` too.
                    if let Some(formals) = pending.formals.as_deref() {
                        let leaf = |ty: Ty| if ty == Ty::UNKNOWN { Ty::Dynamic } else { ty };
                        let positional: Vec<Ty> =
                            formals.positional.iter().map(|f| leaf(f.ty)).collect();
                        let named: Vec<(StringId, Ty)> =
                            formals.named.iter().map(|f| (f.name, leaf(f.ty))).collect();
                        // The `[...]` split rides the synthesized shape:
                        // each positional formal's captured `required`
                        // flag is the written boundary, so `typedef fx([int
                        // c])` is `dynamic Function([int])`, never
                        // `dynamic Function(int)`.
                        let required_positional =
                            u16::try_from(formals.positional.iter().filter(|f| f.required).count())
                                .unwrap_or(u16::MAX);
                        let return_ty = leaf(pending.return_ty);
                        builder.type_args.function_required(
                            0,
                            required_positional,
                            return_ty,
                            &positional,
                            &named,
                            false,
                        )
                    } else {
                        Ty::UNKNOWN
                    }
                }
            };
            builder.decl_kinds.push(AugTarget {
                container: None,
                name,
                kind: AugKind::TypeAlias,
                is_final: false,
                is_mixin_application: false,
                is_const: false,
                is_factory: false,
                is_complete: false,
                head_range: None,
                name_range: range,
            });
            // An `augment typedef` stays an augmentation fragment upstream
            // (the AST keeps `augmentKeyword` past the parser's
            // `typedefAugmentation` report), and `checkUnit` skips every
            // augmentation alias (upstream Dart SDK source,
            // pkg/analyzer/lib/src/error/duplicate_definition_verifier.dart
            // :295-303): it never collides with the declaration already
            // holding its name. A vacant name still declares, so uses of a
            // lone augment alias resolve.
            let augments_sitting = augment.is_some()
                && builder
                    .decls
                    .get(&name)
                    .is_some_and(|decl| decl.kind != MicroKind::TypeParam);
            if !augments_sitting {
                let _ = builder.declare_top(
                    name,
                    range,
                    TopDecl {
                        kind: MicroKind::TypeAlias,
                        type_params: pending.type_params,
                        type_param_names: pending.type_param_names.into_boxed_slice(),
                        type_param_bounds: pending.type_param_bounds.into_boxed_slice(),
                        var_ty,
                        return_ty: Ty::UNKNOWN,
                        formals: None,
                        annotations: pending.annotations.into_boxed_slice(),
                    },
                    TIER_TYPE_ALIAS,
                );
            }
        }
    }

    /// An anonymous-method member opened (`receiver.{ ... }` /
    /// `receiver.=> e` / `receiver.(p) { ... }`, the anonymous-methods
    /// experiment): the punctuation token opens the capture entry. The
    /// null-aware face reads the source lexeme's first byte (`?.`/`?..` are
    /// one token each).
    fn begin_anonymous_method_invocation(&mut self, token: Token) {
        let builder = &mut self.builder;
        let punctuation = builder.span_of(token);
        let null_aware = builder
            .source
            .as_bytes()
            .get(dartq_source::utf16_offset_to_byte(
                builder.source,
                punctuation.offset,
            ))
            == Some(&b'?');
        builder.pending_anon.push(PendingAnonMethod {
            punctuation,
            null_aware,
            parens: None,
            list_depth: 0,
            param_count: 0,
            first_named: false,
            first_optional: false,
            param_ty: None,
            param_seen: false,
            param_fn_typed: false,
            param_name: None,
        });
    }

    /// The anonymous-method member carries no explicit parameter list: no
    /// shape constraint applies (upstream `endAnonymousMethodInvocation`'s
    /// `formals == null` arm).
    fn handle_implicit_formal_parameters(&mut self, _token: Token) {}

    /// The anonymous-method member closed: seal the raw facts. The verdicts
    /// re-derive in the diagnose pass, anchored and ordered exactly like the
    /// upstream pair — the shape check first
    /// (`ast_builder.dart:918-929`, the list dropped on failure), then the
    /// receiver-assignability check on the surviving single required
    /// positional (`resolver.dart:2063-2079`).
    fn end_anonymous_method_invocation(
        &mut self,
        _begin: Token,
        _function_definition: Option<Token>,
        end: Token,
        is_expression: bool,
    ) {
        let builder = &mut self.builder;
        let Some(pending) = builder.pending_anon.pop() else {
            return;
        };
        let body_end = end.range.end();
        let (open, close) = match pending.parens {
            Some((open, Some(close))) => (open, close),
            // A bail between the list's `(` and `)` leaves the pair
            // incomplete — the entry carries no list (under-report).
            _ => {
                builder.anon_methods.push(AnonMethodInvocation {
                    punctuation: pending.punctuation,
                    null_aware: pending.null_aware,
                    parens: None,
                    param_count: 0,
                    first_named: false,
                    first_optional: false,
                    param_ty: None,
                    end: body_end,
                    is_expression,
                    first_param: None,
                });
                return;
            }
        };
        // The first formal's name rides whenever the first formal is a
        // plain required positional with no written annotation and no
        // function-typed suffix — the exact `resolver.dart:1988-1997`
        // injection condition. The formal COUNT never gates it: a
        // multi-formal list is a `wrong_parameter_list` error upstream,
        // but the injection still runs (the extra formals keep meaningful
        // analysis, resolver.dart:2017-2021).
        let first_param = if !pending.first_named
            && !pending.first_optional
            && !pending.param_fn_typed
            && pending.param_ty.is_none()
        {
            pending.param_name
        } else {
            None
        };
        builder.anon_methods.push(AnonMethodInvocation {
            punctuation: pending.punctuation,
            null_aware: pending.null_aware,
            parens: Some((open, close)),
            param_count: pending.param_count,
            first_named: pending.first_named,
            first_optional: pending.first_optional,
            param_ty: pending.param_ty,
            end: body_end,
            is_expression,
            first_param,
        });
    }

    /// An old-style function-typed formal's shape head fired (`bool f(int)`
    /// — the parser probes the shape, then re-walks it emitting the same
    /// events the modern form uses): the capture opens its own level, and
    /// the written return type plus the re-walked formal list fold into
    /// the same `Ty::Function` the modern spelling produces.
    fn begin_function_typed_formal_parameter(&mut self, _token: Token) {
        let builder = &mut self.builder;
        // The anonymous-method capture: an old-style suffix on the FIRST
        // formal (`receiver.(int g(String))`) is the arm upstream's
        // `functionTypedSuffix == null` gate skips — the written head is
        // the return type, never the checked parameter type.
        if let Some(pending) = builder.pending_anon.last_mut()
            && !pending.param_seen
            && builder.formal_depth == pending.list_depth
        {
            pending.param_fn_typed = true;
        }
        builder
            .capture
            .get_or_insert_with(TreeSink::default)
            .begin_function();
    }

    /// The old-style function-typed formal closed: the level seals and the
    /// root arms exactly like `end_function_type` — the formal's own
    /// `end_formal_parameter` reads the interned shape.
    fn end_function_typed_formal_parameter(&mut self, token: Token, question: Option<Token>) {
        self.end_function_type(token, question);
    }

    fn begin_formal_parameters(&mut self, _token: Token, kind: ParserMemberKind) {
        let builder = &mut self.builder;
        // The anonymous-method capture's own list: the `(` span latches and
        // the list's depth records (post-increment), so the per-formal and
        // close events pair against THIS list, never a nested function-type
        // group's.
        let open_span = builder.span_of(_token);
        if let Some(pending) = builder.pending_anon.last_mut()
            && pending.parens.is_none()
        {
            pending.parens = Some((open_span, None));
            pending.list_depth = builder.formal_depth + 1;
        }
        // A formal list under a function-type level is the shape's own
        // formal region: everything before it is the written return type.
        if let Some(site) = builder.capture.as_mut()
            && site.top_is_function()
        {
            site.function_formals_begin();
        }
        // The augment capture's `(` anchor (the executable's own group only).
        if builder.formal_depth == 0 {
            let open_span = builder.span_of(_token);
            if let Some(pending) = &mut builder.pending_aug {
                pending.parens = Some((
                    open_span,
                    SourceRange {
                        offset: 0,
                        length: 0,
                    },
                ));
            }
        }
        // Every depth-0 group opens a fresh formal list. Sibling top-level
        // `Function({…})` type literals — a generated table of `const …
        // Function({required String name})` entries, or typedef RHSes —
        // reuse the same named-formal spellings in independent lists, and
        // keeping the previous list would flag every reuse across siblings
        // as `duplicate_definition`.
        if builder.formal_depth == 0 {
            builder.positional_formals.clear();
            builder.named_formals.clear();
            builder.formal_scope.clear();
        }
        // A depth-0 generalized-function-type group is a type shape, never
        // the executable's own formals: `int Function() topFn(int x)` parses
        // the return annotation's `()` before the name, and attaching at its
        // close would fill the formals slot first-wins and discard the real
        // group that follows (the end guard mirrors this). The header latch
        // waits with it: `T Function() topFn<T>()` parses `<T>` after the
        // annotation, and `attach_type_param_count` only lands while the
        // header is open.
        if builder.formal_depth == 0 && kind != ParserMemberKind::GeneralizedFunctionType {
            // An operator declaration's name token is the operator spelling
            // itself, not an identifier — no `MethodDeclaration` context
            // ever fires for it, so the armed return type (`bool` in
            // `bool operator <(M o)`) goes unclaimed and the entry's
            // `return_ty` would stay `Unknown` (the member face the binary
            // fold's result arm reads). The return type parsed before the
            // name, so it sits armed here; latch it while the spelling is
            // an operator's — every other member claims it at the
            // identifier context unchanged.
            let operator_spelling = builder
                .pending_member
                .as_ref()
                .filter(|p| p.return_ty == Ty::UNKNOWN)
                .and_then(|p| p.shape)
                .filter(|(_, kind, _)| *kind == MemberKind::Method)
                .map(|(spelling, _, _)| spelling)
                .filter(|spelling| {
                    let text = builder.strings.resolve(*spelling);
                    OPERATORS_WITH_ONE_PARAMETER.contains(&text)
                        || matches!(text, "[]" | "[]=" | "~" | "-")
                });
            if operator_spelling.is_some() {
                builder
                    .pending_member
                    .as_mut()
                    .expect("just read")
                    .return_ty = builder.take_armed();
            }
            // The executable's type parameters must all precede its formals.
            builder.executable_header_done = true;
        }
        builder.formal_depth += 1;
    }

    fn begin_optional_formal_parameters(&mut self, token: Token) {
        let builder = &mut self.builder;
        // A `[`/`{` group inside a captured function type's own formal
        // list latches the required/optional boundary on the sink level
        // (the sink guards to `[`; a named group leaves every positional
        // required) — the same relay `crate::bounds`'s sinks run at
        // `alias_optional_group`.
        let opener_range = builder
            .tokens
            .get(token.id as usize)
            .map(dartq_scanner::Token::byte_range);
        if let Some(site) = builder.capture.as_mut()
            && site.top_is_function()
            && let Some(range) = opener_range
        {
            site.function_optional_group(&builder.source[range]);
        }
        // The augment capture's group delimiter (`[` or `{`): the count
        // rows anchor there before falling back to a parameter or the `)`
        // (the oracle's `formalParameterList.leftDelimiter`).
        if builder.formal_depth == 1 {
            let group_span = builder.span_of(token);
            if let Some(pending) = &mut builder.pending_aug {
                pending.group_open = Some(group_span);
            }
        }
    }

    fn end_formal_parameters(
        &mut self,
        _count: usize,
        _begin: Token,
        end: Token,
        kind: ParserMemberKind,
    ) {
        let builder = &mut self.builder;
        // The anonymous-method capture's list closed: the `)` span and the
        // declared count seal it (the event fires while still inside the
        // list — the guard reads the pre-decrement depth).
        let close_span = builder.span_of(end);
        if let Some(pending) = builder.pending_anon.last_mut()
            && matches!(pending.parens, Some((_, None)))
            && builder.formal_depth == pending.list_depth
        {
            if let Some((_, slot)) = &mut pending.parens {
                *slot = Some(close_span);
            }
            pending.param_count = u16::try_from(_count).unwrap_or(u16::MAX);
        }
        // The augment capture's `)` anchor closes with the group.
        if builder.formal_depth == 1 {
            let close_span = builder.span_of(end);
            if let Some(pending) = &mut builder.pending_aug
                && let Some((left, _)) = pending.parens
            {
                pending.parens = Some((left, close_span));
            }
        }
        builder.formal_depth -= 1;
        // Symmetric with the begin guard: a depth-0 function-type group
        // leaves the executable's formals slot untouched for the real
        // parameter list that follows it.
        if builder.formal_depth == 0 && kind != ParserMemberKind::GeneralizedFunctionType {
            builder.attach_formals();
        }
    }

    fn handle_no_formal_parameters(&mut self, _token: Token, _kind: ParserMemberKind) {
        let builder = &mut self.builder;
        builder.executable_header_done = true;
    }

    /// The `=`/`:` separator of an optional formal's default clause — the
    /// augment capture's `constantInitializer` marker and the
    /// `default_value_already_specified_in_augmentation_chain` anchor
    /// (upstream `defaultClause.separator`). Latched only inside an
    /// `augment` declaration's own parameter list, drained by
    /// `end_formal_parameter` into [`AugmentFormal::default_separator`].
    fn handle_valued_formal_parameter(
        &mut self,
        equals: Token,
        _end: Token,
        _kind: FormalParameterKind,
    ) {
        let builder = &mut self.builder;
        if builder.formal_depth == 1 && builder.pending_aug.is_some() {
            builder.aug_default_separator = Some(builder.span_of(equals));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_formal_parameter(
        &mut self,
        token: Token,
        _kind: ParserMemberKind,
        required: Option<Token>,
        covariant_kw: Option<Token>,
        _var_final_or_const: Option<Token>,
    ) {
        let builder = &mut self.builder;
        // Only the executable's own group feeds the augment capture (a
        // function-type shape's nested list is the shape's columns).
        if builder.formal_depth == 1 && builder.pending_aug.is_some() {
            builder.aug_formal_start = Some((
                builder.span_of(token),
                covariant_kw.map(|t| builder.span_of(t)),
                required.map(|t| builder.span_of(t)),
            ));
        }
        // The star preceding a depth-1 formal binds to it — the
        // `deprecated_member_use` parameter face's model side (upstream
        // `element_usage_detector.dart`'s
        // `_visitParametersAndArguments` reads the PARAMETER's metadata).
        // `end_formal_parameter` drains this latch under the resolved
        // owner join; a star that pends outside a depth-1 formal stays in
        // `pending_annotations` for the declaration boundary to claim.
        if builder.formal_depth == 1 && !builder.pending_annotations.is_empty() {
            builder.formal_param_annotations = std::mem::take(&mut builder.pending_annotations);
        } else {
            builder.formal_param_annotations.clear();
        }
    }

    fn handle_async_modifier(&mut self, _async_kw: Option<Token>, _star: Option<Token>) {
        let builder = &mut self.builder;
        builder.executable_header_done = true;
    }

    #[allow(clippy::too_many_arguments)]
    fn end_formal_parameter(
        &mut self,
        var_or_final: Option<Token>,
        covariant_kw: Option<Token>,
        this_keyword: Option<Token>,
        super_keyword: Option<Token>,
        _period_after_this_or_super: Option<Token>,
        name: Token,
        initializer_start: Option<Token>,
        initializer_end: Option<Token>,
        kind: FormalParameterKind,
        member_kind: ParserMemberKind,
    ) {
        // The anonymous-method capture's first formal: the shape bits and
        // the written annotation (read off the armed type before the
        // existing capture consumes it — an unannotated formal arms
        // nothing, the receiver's type flows in upstream). An old-style
        // function-typed suffix already flagged itself: the armed head is
        // its return type, not the checked type.
        let builder = &mut self.builder;
        // #3419: the first formal's name span — read before the mutable
        // pending borrow below takes the builder.
        let name_span = builder.span_of(name);
        if let Some(pending) = builder.pending_anon.last_mut()
            && !pending.param_seen
            && builder.formal_depth == pending.list_depth
        {
            pending.param_seen = true;
            pending.first_named = matches!(
                kind,
                FormalParameterKind::RequiredNamed | FormalParameterKind::OptionalNamed
            );
            pending.first_optional = !matches!(kind, FormalParameterKind::RequiredPositional);
            // The slot the receiver's static type injects into when the
            // formal carries no written annotation and no function-typed
            // suffix (the seal below owns the surviving-list gating).
            pending.param_name = Some(name_span);
            if !pending.param_fn_typed
                && let (Some(ty), Some(range)) = (builder.armed_ty, builder.armed_ty_range)
                && ty != Ty::UNKNOWN
            {
                pending.param_ty = Some((ty, range));
            }
        }
        // A formal inside a function-type shape: an open function level at
        // the capture top (the formal's own type already closed) — depth ≥ 2
        // under an executable, or depth 1 for a top-level `typedef F =
        // R Function(...)` RHS, whose list opens at depth 0.
        let in_shape = self.builder.formal_depth != 1
            || self
                .builder
                .capture
                .as_ref()
                .is_some_and(super::capture::TreeSink::top_is_function);
        if in_shape {
            // Its name/kind feeds the shape's columns — named formals trail
            // the positional ones, exactly like record fields.
            let builder = &mut self.builder;
            let named = matches!(
                kind,
                FormalParameterKind::RequiredNamed | FormalParameterKind::OptionalNamed
            );
            let formal_name = named.then(|| builder.name_of(name)).flatten();
            if let Some(site) = builder.capture.as_mut()
                && site.top_is_function()
            {
                site.function_formal_end(named, formal_name);
            }
            // A depth-1 shape formal still joins the list-level walk below
            // (the within-list `duplicate_definition` check of a top-level
            // `void Function({int d, int d})` reads it); the depth-0
            // function-type group never attaches its formals to an
            // executable.
            if self.builder.formal_depth != 1 {
                return;
            }
        }
        let builder = &mut self.builder;
        // The name slot's own token: a typed formal with no identifier (a
        // function type's `Void Function(Int32, VarArgs<(Int32, Int32)>)`
        // members, a true-junk slot behind a type) arrives as the CURRENT
        // token — a `,`/`)`/literal — which the oracle never treats as a
        // name (`parser_impl.dart:2229` consumes a name only
        // `if (next.isIdentifier)`, and the duplicate scope bails on a
        // null/synthetic identifier). Such a slot never joins the list's
        // name scope, so two of them never fake a duplicate.
        let name_token = name;
        // A parser-inserted synthetic name is a RECOVERED slot, not a
        // discardable one: a stray separator with nothing in front of it
        // (`void f(, a)`, `void f(a,, b)`) or a name-less `(`-suffix
        // formal. Upstream's `ensureIdentifier` mints the same zero-width
        // identifier into the stream, and the recovered
        // `SimpleFormalParameter` it names stays in the formal list — the
        // element model counts it, so `topBadStart(, a)` requires two
        // positional arguments (the `arg_param_trailing_comma` family's
        // `not_enough_positional_arguments` text). The placeholder is the
        // empty spelling (the element model's name for a null identifier)
        // and never joins the list's name scope: `names_a_slot` reads a
        // synthetic token as neither identifier nor keyword, so two empty
        // slots never fake a `duplicate_definition` row.
        let (name, range) = match builder.capture_name(name) {
            Some(pair) => pair,
            None => (builder.strings.intern(""), builder.span_of(name_token)),
        };
        let ty = builder.take_armed();
        // The augment capture's own formal row: the written type pair and
        // the modifier spans the parameter checks compare.
        if let (Some(pending), Some((start, covariant_kw, required_kw))) = (
            builder.pending_aug.as_mut(),
            builder.aug_formal_start.take(),
        ) {
            // An initializing `this.x`/`super.x` formal on an augment
            // constructor is itself a completeness source (upstream
            // `ConstructorFragmentImpl.isComplete` counts
            // `initializingFormals`/`superFormalParameters`).
            if this_keyword.is_some() || super_keyword.is_some() {
                pending.ctor_completion = true;
            }
            let explicit_ty = (ty != Ty::UNKNOWN && ty != Ty::Never)
                .then_some(ty)
                .zip(builder.armed_ty_range.take());
            let (required_positional, optional_positional, named) = match kind {
                FormalParameterKind::RequiredPositional => (true, false, false),
                FormalParameterKind::OptionalPositional => (false, true, false),
                FormalParameterKind::RequiredNamed | FormalParameterKind::OptionalNamed => {
                    (false, false, true)
                }
            };
            pending.formals.push(AugmentFormal {
                name: Some(name),
                name_range: range,
                full_range: SourceRange {
                    offset: start.offset,
                    length: range.end().saturating_sub(start.offset),
                },
                ty: explicit_ty.map(|(ty, _)| ty),
                ty_range: explicit_ty.map(|(_, range)| range),
                required_positional,
                optional_positional,
                named,
                covariant_kw,
                required_kw,
                // The default clause's `=`/`:` separator — latched at
                // `handle_valued_formal_parameter` (upstream
                // `defaultClause.separator`, the
                // `default_value_already_specified_in_augmentation_chain`
                // anchor and the `constantInitializer` marker).
                default_separator: std::mem::take(&mut builder.aug_default_separator),
            });
        }
        // An initializing `this.x`/`super.x` formal on any open constructor
        // (introductory or augment — `ctor_open` covers both) is a
        // completeness source for the intro's `AugTarget` row.
        if (this_keyword.is_some() || super_keyword.is_some())
            && let Some(capture) = builder.ctor_open.as_mut()
        {
            capture.completion = true;
        }
        let required = matches!(
            kind,
            FormalParameterKind::RequiredPositional | FormalParameterKind::RequiredNamed
        );
        // The default value's verbatim text, `=`/`:` separator through the
        // expression (the renderer spells it back; the separator itself is
        // outside the start token). A synthetic boundary token (recovery)
        // is not in the token table — the argument-less direction.
        let default_value = match (initializer_start, initializer_end) {
            (Some(start), Some(end)) => builder.intern_span_text(start, end),
            _ => None,
        };
        let covariant = covariant_kw.is_some();
        // The declaring formal's own field is `final` only behind the
        // written `final` keyword: `var int a` induces a mutable field
        // (upstream `fieldFragment.isFinal = formalParameter.isFinal`,
        // element_builder.dart:2090-2092).
        let declaring_final = var_or_final.is_some_and(|token| {
            builder.kind_of(token) == Some(TokenKind::Keyword(Keyword::Final))
        });
        // A primary-constructor formal with a `var`/`final` keyword
        // declares an instance field (`FieldFormalParameterElement
        // .isDeclaring`, element_builder.dart:2089-2099 — the only gate is
        // `finalOrVarKeyword != null`, so the field exists for every
        // container kind the head parses under, mixins and extensions
        // included): bodies read it bare and instances through the member
        // walk. No field-declaration event fires for it, so the capture
        // introduces the member here; it stays out of the declaration-site
        // log — the official verifier never visits it in the plain field
        // walk, the primary-constructor face owns its unused-ness
        // (unused_local_elements_verifier.dart:887-920). An extension
        // type keeps its own arm below — its representation formal is a
        // field for every keyword shape (`var` included) and is always
        // `final`, so the shared arm must not shadow it first.
        if member_kind == ParserMemberKind::PrimaryConstructor
            && var_or_final.is_some()
            && this_keyword.is_none()
            && super_keyword.is_none()
            && builder
                .containers
                .last()
                .is_some_and(|open| open.kind != ContainerKind::ExtensionType)
        {
            let open = builder.containers.last_mut().expect("checked above");
            open.members.or_insert_with(name, || MemberEntry {
                kind: MemberKind::Field,
                // A declaring formal's fragment is an augmentation only when
                // its PRIMARY is (an augmenting extension type's head — the
                // class/mixin/extension parents leave it an introduction).
                is_augment: false,
                is_static: false,
                is_abstract: false,
                is_external: false,
                is_final: declaring_final,
                // A declaring formal's field is never `const`.
                is_const: false,
                // A `covariant` declaring formal marks its induced field's
                // setter parameter covariant — the same mark
                // `fieldFragment.isExplicitlyCovariant` carries (upstream
                // `covariant var A foo`).
                covariant,
                type_params: 0,
                type_param_names: Box::default(),
                type_param_bounds: Box::default(),
                var_ty: ty,
                return_ty: Ty::UNKNOWN,
                formals: None,
                annotations: Box::default(),
                name_range: range,
            });
            // The declaring formal's field claims its induced accessors in
            // the member scope: the getter always, the setter when the
            // field is not final (upstream `_checkClassMembers`' primary
            // constructor arm claims `fieldElement.getter` and, `if
            // (fieldElement.setter case var setter?)`, the setter —
            // member_duplicate_definition_verifier.dart:64-97). The claim
            // runs BEFORE the body members, so a body member re-declaring
            // the name reports at its own token.
            builder.member_dup_claim(name, false, DUP_GETTER, range);
            if !declaring_final {
                builder.member_dup_claim(name, false, DUP_SETTER, range);
            }
        }
        // A positional `super.name` formal carries the marker so the
        // use-site patch can count the forwards preceding it
        // (`element.dart` `indexIn` indexes the associated parameter by
        // the forward's own index among the super formals — an annotated
        // forward (`Txt super.s`) carries its written type instead of the
        // sentinel yet still displaces the count). Positional formals
        // cannot declare defaults, so the slot is free; named forwards
        // associate by spelling and never need the count.
        let positional_super_forward = super_keyword.is_some()
            && !matches!(
                kind,
                FormalParameterKind::RequiredNamed | FormalParameterKind::OptionalNamed
            );
        let formal = Formal {
            name,
            ty: if super_keyword.is_some() && ty == Ty::UNKNOWN {
                // A `super.name` formal forwards to the super constructor's
                // associated parameter: without a written annotation its
                // static type is that parameter's declared type
                // (`SuperFormalParameterElement.type`), never the local
                // field's and never `dynamic`. The association crosses
                // containers (the superclass may live in another unit), so
                // the capture parks the question in a `Never` sentinel —
                // `Ty::Never` never occurs in captured annotations (a
                // written `Never` stays a named type) — and the invocation
                // layer's formal patch resolves it against the super
                // constructor's formals at the use site.
                Ty::Never
            } else if ty == Ty::UNKNOWN
                && default_value.is_none()
                && builder
                    .containers
                    .last()
                    .is_some_and(|open| open.kind == ContainerKind::ExtensionType)
            {
                // An extension type's untyped representation formal reads
                // `Object?`, never `dynamic` — the declaring formal is
                // implicitly `final`, and the element model's default
                // branch gives it `Object?` (the this-block bodies read
                // `x` against `Object?`, the representation type spells
                // `Object?`). A written default value keeps the
                // declared-default `dynamic` posture.
                Ty::Named {
                    name: builder.strings.intern("Object"),
                    nullable: true,
                    args: ArgListId::EMPTY,
                }
            } else {
                ty
            },
            required,
            covariant,
            default_value: if positional_super_forward {
                Some(builder.strings.intern("super.forward"))
            } else {
                default_value
            },
        };
        // `checkParameters` shares ONE `_FormalParameterDuplicateIdentifierScope`
        // across the whole list — a positional formal's name collides with a
        // named formal's and vice versa (duplicate_definition_verifier.dart
        // :56-82; the `parameters_*` census rows report positional collisions
        // the named-only scan missed). Two gates shape the row:
        //
        // - the wildcard gate: `this._` is a FieldFormalParameterElement —
        //   never a wildcard — while `super._` and a `var`/`final`
        //   primary-constructor declaring formal are ordinary parameters and
        //   DO wildcard (upstream :444-457 reads the element kind, not the
        //   keyword). A wildcard never enters the scope, so it neither
        //   collides nor blocks: `void f(int _, int _)` is silent under the
        //   feature and reports without it, and `A(int _, this._)` is silent
        //   in BOTH (the plain formal is skipped, the field formal claims an
        //   empty scope);
        // - the name-slot gate: a formal whose name token is not an
        //   identifier (a function type's unnamed parameters, a true-junk
        //   slot behind a type) never joins the scope — the oracle's
        //   `checkParameters` skips the null identifier outright.
        let is_named = matches!(
            kind,
            FormalParameterKind::RequiredNamed | FormalParameterKind::OptionalNamed
        );
        let wildcard_shaped = builder.strings.resolve(name) == "_"
            && this_keyword.is_none()
            && !(member_kind == ParserMemberKind::PrimaryConstructor && var_or_final.is_some());
        if builder.names_a_slot(name_token) {
            // A prior non-wildcard claim is the hard collision (both
            // readings report it); a wildcard-only prior collides only
            // while the feature is off, so its row parks in the wildcard
            // log (dropped on a feature-enabled unit).
            //
            // The row's code reads the FIRST same-name hard claim, not the
            // immediate predecessor: the oracle's scope keeps the first
            // node out of a colliding run (`_DuplicateIdentifierScope.add`
            // only inserts into an empty slot), so three `this.x` formals
            // pair the second and the third with the first.
            let prior_hard = builder
                .formal_scope
                .iter()
                .find(|&&(prior, wildcard, _)| prior == name && !wildcard);
            let prior_any = builder
                .formal_scope
                .iter()
                .any(|&(prior, _, _)| prior == name);
            let field_formal = this_keyword.is_some();
            if prior_any {
                if wildcard_shaped || prior_hard.is_none() {
                    builder.record_wildcard_duplicate(range);
                } else {
                    let prior_field_formal = prior_hard.is_some_and(|&(_, _, ff)| ff);
                    builder.record_duplicate(name, range, prior_field_formal && field_formal);
                }
            }
            builder
                .formal_scope
                .push((name, wildcard_shaped, field_formal));
        }
        // The formal's own star — drained from the latch `begin_formal_
        // parameter` armed — joins the side-map under the resolved owner
        // join (the `deprecated_member_use` parameter face reads it off
        // the call site's label pairing). A local/anonymous or
        // function-typed shape's formal binds to no modeled owner — its
        // star drops (the declaration's own pending buffer is untouched).
        // Empty when the formal carried no metadata (the tag-absent
        // direction).
        let modeled_owner = matches!(
            member_kind,
            ParserMemberKind::NonStaticMethod
                | ParserMemberKind::StaticMethod
                | ParserMemberKind::TopLevelMethod
                | ParserMemberKind::ExtensionNonStaticMethod
                | ParserMemberKind::ExtensionStaticMethod
                | ParserMemberKind::ExtensionTypeNonStaticMethod
                | ParserMemberKind::ExtensionTypeStaticMethod
                | ParserMemberKind::PrimaryConstructor
                | ParserMemberKind::Factory
        );
        if modeled_owner
            && !builder.formal_param_annotations.is_empty()
            && let Some(owner) = builder.formal_owner_key()
        {
            builder
                .formal_annotations
                .or_insert_with(owner, NameMapBuilder::default)
                .insert(
                    name,
                    std::mem::take(&mut builder.formal_param_annotations).into_boxed_slice(),
                );
        }
        builder.formal_param_annotations.clear();
        if is_named {
            builder.named_formals.push(formal);
        } else {
            builder.positional_formals.push(formal);
        }
        // An extension type's primary-constructor formals double as the
        // representation-field facts (`error_verifier.dart:5340-5460`
        // reads `formalParameters.first`); the header window keeps body
        // member formals out.
        if builder.header_capture_open
            && builder
                .containers
                .last()
                .is_some_and(|open| open.kind == ContainerKind::ExtensionType)
        {
            // The representation field's fragment shares its primary's
            // augment rule: an `augment extension type` head marks the
            // primary (and every formal-derived field) an augmentation.
            let rep_is_augment = builder
                .containers
                .last()
                .is_some_and(|open| open.augment_kw.is_some());
            let open = builder.containers.last_mut().expect("checked above");
            open.primary_formals.push(RepFormal {
                formal,
                name_range: range,
            });
            // The representation field is also the extension type's own
            // public instance member — the oracle's element model keeps it
            // as `fields.first`, so `money.cents` resolves through the
            // ordinary member walk (extension_type's interface includes the
            // representation's getter). Register it as a Field; a body
            // member redeclaring the name reports the duplicate upstream
            // (keep-first leaves the rep entry untouched). The member face
            // reads the formal's own type — the untyped spelling's
            // `Object?` default rides along, so this-block reads over `x`
            // check against `Object?`.
            let rep_ty = formal.ty;
            open.members.or_insert_with(name, || MemberEntry {
                kind: MemberKind::Field,
                is_augment: rep_is_augment,
                is_static: false,
                is_abstract: false,
                is_external: false,
                is_final: true,
                is_const: false,
                // The representation formal is always `final` — no induced
                // setter exists for the flag to mark.
                covariant: false,
                type_params: 0,
                type_param_names: Box::default(),
                type_param_bounds: Box::default(),
                var_ty: rep_ty,
                return_ty: Ty::UNKNOWN,
                formals: None,
                annotations: Box::default(),
                name_range: range,
            });
            // The representation field's induced getter claims the
            // instance scope (the representation formal is `final` — no
            // setter face). An augmenting extension type's representation
            // getter is an augmentation fragment: it neither checks nor
            // claims (member_duplicate_definition_verifier.dart:307-309).
            if !rep_is_augment {
                builder.member_dup_claim(name, false, DUP_GETTER, range);
            }
        }
    }
}

#[cfg(test)]
#[path = "diagnose/ticket_2934_tests.rs"]
mod ticket_2934_tests;

/// The shape of one numeric literal run: `int` for a plain-digit or hex
/// spelling, `double` once a `.`, `e`, or `E` marker appears outside the
/// hex prefix. Anything else (a member access glued to a literal, an
/// invalid suffix letter) is not a literal this face can type.
enum LiteralShape {
    Int,
    Double,
}

fn numeric_literal_shape(bytes: &[u8]) -> Option<LiteralShape> {
    let is_hex = bytes.len() > 2 && bytes[0] == b'0' && (bytes[1] | 0x20) == b'x';
    if is_hex {
        let hex_only = bytes[2..]
            .iter()
            .all(|b| b.is_ascii_hexdigit() || *b == b'_');
        return hex_only.then_some(LiteralShape::Int);
    }
    let mut saw_dot = false;
    let mut saw_exp = false;
    for (index, &b) in bytes.iter().enumerate() {
        match b {
            b'0'..=b'9' | b'_' => {}
            b'.' if !saw_dot && !saw_exp => saw_dot = true,
            b'e' | b'E' if !saw_exp && index > 0 => saw_exp = true,
            _ => return None,
        }
    }
    // An exponent marker without a following digit (`1e`) is not a
    // literal this face claims; the leading position rules out `e`
    // starting the run (the digit-first caller guarantees it).
    if saw_exp && !bytes.iter().any(|&b| b.is_ascii_digit() && b != b'_') {
        return None;
    }
    Some(if saw_dot || saw_exp {
        LiteralShape::Double
    } else {
        LiteralShape::Int
    })
}

/// The constructor head's `errorRange` (upstream Dart SDK source,
/// `pkg/analyzer/lib/src/dart/ast/ast.dart` `ConstructorDeclarationImpl
/// .errorRange`): the `typeName` token through the selector name when a
/// type name is written, else the `factory` keyword through the name. The
/// unnamed spellings collapse to the token that is present — `factory A()`
/// reads `A`, `factory ()` reads `factory` alone. ASCII sources only: the
/// reverse byte↔UTF-16 mapping is not worth a hop for a head, and a
/// non-ASCII file keeps the row silent.
fn ctor_head_range(
    source: &str,
    strings: &StringTable,
    factory_kw: SourceRange,
    container: StringId,
) -> Option<SourceRange> {
    if !source.is_ascii() {
        return None;
    }
    let bytes = source.as_bytes();
    let skip_trivia = |mut at: usize| {
        while at < bytes.len() && bytes[at].is_ascii_whitespace() {
            at += 1;
        }
        at
    };
    let is_name = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$';
    let mut at = skip_trivia(factory_kw.end() as usize);
    if bytes.get(at).is_none_or(|b| !is_name(*b)) {
        return Some(factory_kw);
    }
    let head_start = at;
    while at < bytes.len() && is_name(bytes[at]) {
        at += 1;
    }
    let spelled = source.get(head_start..at)?;
    let after = skip_trivia(at);
    if bytes.get(after) == Some(&b'.') {
        let mut name = skip_trivia(after + 1);
        let name_start = name;
        while name < bytes.len() && is_name(bytes[name]) {
            name += 1;
        }
        if name == name_start {
            return None;
        }
        return Some(SourceRange {
            offset: head_start as u32,
            length: (name - head_start) as u32,
        });
    }
    if spelled == strings.resolve(container) {
        return Some(SourceRange {
            offset: head_start as u32,
            length: (at - head_start) as u32,
        });
    }
    Some(SourceRange {
        offset: factory_kw.offset,
        length: (at as u32) - factory_kw.offset,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dartq_language::{FeatureSet, LanguageVersion};
    use dartq_scanner::ScanConfig;
    use dartq_source::FileTable;
    use std::path::Path;

    fn build(source: &str, strings: &StringTable) -> FileElements {
        let mut files = FileTable::new();
        let file = files.intern(Path::new("test.dart"));
        let result = dartq_scanner::scan(
            source,
            ScanConfig {
                enable_triple_shift: true,
                enable_augmentations: true,
            },
            file,
        );
        assert!(
            result.diagnostics.is_empty(),
            "scanner diagnostics: {:?}",
            result.diagnostics
        );
        let features = ParserFeatures::from_feature_set(FeatureSet::for_language_version(
            LanguageVersion::new(3, 15),
        ));
        collect(source, &result.tokens, features, strings)
    }

    fn id(strings: &StringTable, name: &str) -> StringId {
        strings.intern(name)
    }

    /// The initializer-inference scanners anchor at the name token's byte
    /// end ([`Builder::byte_end_of`]); a non-ASCII unit shifts that off
    /// the UTF-16 span (the astral emoji is 4 bytes but 2 UTF-16 units),
    /// and the inference must still read the initializer past it.
    #[test]
    fn initializer_inference_anchors_on_byte_offsets_in_non_ascii_units() {
        let strings = StringTable::new();
        let elements = build(
            "const emoji = '\u{1F600}';\nconst kDefaultBufferSize = 1024 * 1024;",
            &strings,
        );
        let decl = elements
            .decl(id(&strings, "kDefaultBufferSize"))
            .expect("decl captured");
        assert_eq!(decl.var_ty, Ty::named(id(&strings, "int")));
    }

    /// Declaration capture across the full top-level surface.
    #[test]
    fn captures_top_level_declarations() {
        let strings = StringTable::new();
        let elements = build(
            "class C<T> {} \
             enum E { a, b } \
             mixin M {} \
             extension Ext on int {} \
             extension on String {} \
             typedef Alias = void Function(); \
             typedef OldFn(int x); \
             void fnTop(int a) {} \
             int get getterTop => 1; \
             set setterTop(int v) {} \
             final varTop = 0;",
            &strings,
        );
        let kind = |name: &str| {
            elements
                .decl(id(&strings, name))
                .map(|decl| decl.kind)
                .expect(name)
        };
        assert_eq!(kind("C"), MicroKind::Class);
        assert_eq!(kind("E"), MicroKind::Enum);
        assert_eq!(kind("M"), MicroKind::Mixin);
        assert_eq!(kind("Ext"), MicroKind::Extension);
        assert_eq!(kind("Alias"), MicroKind::TypeAlias);
        assert_eq!(kind("OldFn"), MicroKind::TypeAlias);
        assert_eq!(kind("fnTop"), MicroKind::TopLevelFn);
        assert_eq!(kind("getterTop"), MicroKind::TopLevelFn);
        // Setters live under `name=`.
        assert!(elements.decl(id(&strings, "setterTop")).is_none());
        assert_eq!(kind("setterTop="), MicroKind::TopLevelFn);
        assert_eq!(kind("varTop"), MicroKind::TopLevelVar);
        // Type parameters land in the name set tagged typeParam.
        assert_eq!(kind("T"), MicroKind::TypeParam);
    }

    /// The alias right-hand type capture: a modern `typedef` keeps its RHS
    /// type — a parameterized alias in the written shape (its parameter
    /// spellings ride as bare `Ty::Named` leaves; the use-site substitution
    /// faces apply the written arguments), the old-style spelling keeps
    /// `Unknown` (its shape rides no single armed annotation).
    #[test]
    fn captures_typedef_alias_right_hand_type() {
        let strings = StringTable::new();
        let elements = build(
            "typedef IntAlias = int; \
             typedef F = void Function(); \
             typedef G<T> = int; \
             typedef Old(int x);",
            &strings,
        );
        assert_eq!(
            elements
                .decl(id(&strings, "IntAlias"))
                .expect("IntAlias")
                .var_ty,
            Ty::named(id(&strings, "int"))
        );
        assert!(
            matches!(
                elements.decl(id(&strings, "F")).expect("F").var_ty,
                Ty::Function { .. }
            ),
            "the function-typed RHS capture answers"
        );
        assert_eq!(
            elements.decl(id(&strings, "G")).expect("G").var_ty,
            Ty::named(id(&strings, "int")),
            "the parameterized RHS captures in the written shape"
        );
        // #2813: the old-style function-typed alias captures its
        // synthesized right-hand face (the unwritten return reads
        // `dynamic`) instead of the pre-capture `Unknown`.
        assert_eq!(
            elements
                .decl(id(&strings, "Old"))
                .expect("Old")
                .var_ty
                .render(&strings, elements.type_args()),
            "dynamic Function(int)"
        );
    }

    /// Member sets: method/getter/setter/field with the static/instance bit,
    /// enum constants as static fields.
    #[test]
    fn captures_member_sets_with_static_bit() {
        let strings = StringTable::new();
        let elements = build(
            "class C { \
               void m() {} \
               static void sm() {} \
               int get g => 1; \
               static int get sg => 1; \
               set s(int v) {} \
               static set ss(int v) {} \
               int a = 0, b = 1; \
               static int sa = 2; \
             } \
             enum E { x, y; void m() {} }",
            &strings,
        );
        let member = |class_name: &str, name: &str| {
            elements
                .container(id(&strings, class_name))
                .expect(class_name)
                .members
                .get(&id(&strings, name))
                .unwrap_or_else(|| panic!("member {class_name}.{name}"))
        };
        assert_eq!(member("C", "m").kind, MemberKind::Method);
        assert!(!member("C", "m").is_static);
        assert_eq!(member("C", "sm").kind, MemberKind::Method);
        assert!(member("C", "sm").is_static);
        assert_eq!(member("C", "g").kind, MemberKind::Getter);
        assert_eq!(member("C", "sg").kind, MemberKind::Getter);
        assert!(member("C", "sg").is_static);
        // Setters under `name=`, tagged Setter.
        assert!(
            !elements
                .container(id(&strings, "C"))
                .unwrap()
                .members
                .contains_key(&id(&strings, "s"))
        );
        assert_eq!(member("C", "s=").kind, MemberKind::Setter);
        assert_eq!(member("C", "ss=").kind, MemberKind::Setter);
        assert!(member("C", "ss=").is_static);
        // Group fields `int a, b` both captured with the group's bit and the
        // group's declared type.
        assert_eq!(member("C", "a").kind, MemberKind::Field);
        assert!(!member("C", "a").is_static);
        assert_eq!(member("C", "b").kind, MemberKind::Field);
        assert_eq!(member("C", "a").var_ty, Ty::named(id(&strings, "int")));
        assert_eq!(member("C", "b").var_ty, Ty::named(id(&strings, "int")));
        assert!(member("C", "sa").is_static);
        // Enum constants are static fields; real members are instance ones.
        assert_eq!(member("E", "x").kind, MemberKind::Field);
        assert!(member("E", "x").is_static);
        assert!(!member("E", "m").is_static);
    }

    /// Superclass edges: extends (qualified keeps the bare name) and the
    /// named mixin application's head type; no edge without extends.
    #[test]
    fn captures_superclass_edges() {
        let strings = StringTable::new();
        let elements = build(
            "class B {} \
             class C extends B {} \
             class Q extends p.S {} \
             class D = B with M; \
             class N {}",
            &strings,
        );
        let superclass = |name: &str| {
            elements
                .container(id(&strings, name))
                .expect(name)
                .superclass
        };
        assert_eq!(superclass("C"), Some(id(&strings, "B")));
        assert_eq!(
            superclass("Q"),
            Some(id(&strings, "S")),
            "qualified keeps S"
        );
        assert_eq!(superclass("D"), Some(id(&strings, "B")), "head type");
        assert_eq!(superclass("N"), None);
    }

    /// Formal tables: positional (required-first, with types) and named;
    /// nested function-typed formals do not pollute the outer table;
    /// getters/setters carry their declared shapes.
    ///
    /// RED (parser gap, #339): a function-typed formal with a committed
    /// return type (`void cb(int inner)?`) never enters the inline
    /// function-type path — `parse_formal_parameter` detects the bare-`(`
    /// follower only when `type_info` is `NoType`
    /// (`formal_params.rs`, `before_inline_function_type` gate) — so `cb`
    /// parses as a plain formal, the orphaned `(` trips the named-group
    /// recovery ("Expected '}'"), and every following formal (`outer`)
    /// is dropped: `g`'s named table captures `["cb"]` only. Event trace:
    /// `begin_named_group | end_formal(cb) | REPORT Expected '}' |
    /// end_named_group count=1`. Un-reds when the parser detects the
    /// type+name+`(` shape (official parser_impl.dart:2221-2264).
    #[test]
    fn captures_formals() {
        let strings = StringTable::new();
        let elements = build(
            "void f(int a, {int? b, required int c}) {} \
             void g({void cb(int inner)?, int outer = 1}) {} \
             class C { \
               void m(int x, {required int y}) {} \
               int get gg => 1; \
             } \
             void plain(int a) {}",
            &strings,
        );
        let formals = |name: &str| {
            elements
                .decl(id(&strings, name))
                .expect(name)
                .formals
                .as_deref()
                .map(|f| {
                    (
                        f.positional.iter().map(|p| p.name).collect::<Vec<_>>(),
                        f.named.iter().map(|p| p.name).collect::<Vec<_>>(),
                    )
                })
        };
        let (pos, named) = formals("f").expect("f formals");
        assert_eq!(pos, vec![id(&strings, "a")]);
        assert_eq!(named, vec![id(&strings, "b"), id(&strings, "c")]);
        let (pos, named) = formals("g").expect("g formals");
        assert!(pos.is_empty(), "nested depth-2 names are excluded");
        assert_eq!(named, vec![id(&strings, "cb"), id(&strings, "outer")]);
        let (pos, _) = formals("plain").expect("plain formals");
        assert_eq!(pos, vec![id(&strings, "a")]);
        let m = elements
            .container(id(&strings, "C"))
            .unwrap()
            .members
            .get(&id(&strings, "m"))
            .unwrap();
        let f = m.formals.as_deref().unwrap();
        assert_eq!(f.named[0].name, id(&strings, "y"));
        assert!(f.named[0].required);
        // Formal declared types: `int a` non-nullable, `int? b` nullable.
        let f = elements
            .decl(id(&strings, "f"))
            .unwrap()
            .formals
            .as_deref()
            .unwrap();
        assert_eq!(f.positional[0].ty, Ty::named(id(&strings, "int")));
        assert_eq!(
            f.named[0].ty,
            Ty::Named {
                name: id(&strings, "int"),
                nullable: true,
                args: ArgListId::EMPTY,
            }
        );
        let gg = elements
            .container(id(&strings, "C"))
            .unwrap()
            .members
            .get(&id(&strings, "gg"))
            .unwrap();
        assert!(gg.formals.is_none());
    }

    /// Old-style function-typed formals capture the written function
    /// shape (`bool f(int)`): the shape folds into a first-class
    /// [`Ty::Function`] — return type, formals, and the trailing `?` —
    /// never the bare return head nor `Unknown`. The next ordinary formal
    /// keeps its own written type, and a formal with no written type at
    /// all stays `Unknown`.
    #[test]
    fn function_typed_formals_capture_the_written_shape() {
        let strings = StringTable::new();
        let elements = build(
            "void h(void cb(int inner), bool ok) {} \
             void k(List<int>? g()) {} \
             void n(int a, bool b) {}",
            &strings,
        );
        let positional = |name: &str| {
            elements
                .decl(id(&strings, name))
                .expect(name)
                .formals
                .as_deref()
                .expect("formals")
                .positional
                .to_vec()
        };
        let h = positional("h");
        assert_eq!(h.len(), 2);
        // `void cb(int inner)`: the whole shape is the formal's type.
        assert_eq!(h[0].name, id(&strings, "cb"));
        assert_eq!(
            h[0].ty.render(&strings, elements.type_args()),
            "void Function(int)"
        );
        assert_eq!(h[1].ty, Ty::named(id(&strings, "bool")));
        let k = positional("k");
        assert_eq!(k[0].name, id(&strings, "g"));
        // `List<int>? g()`: the return type rides the shape (`?` on the
        // return, not on the function type).
        assert_eq!(
            k[0].ty.render(&strings, elements.type_args()),
            "List<int>? Function()"
        );
        let n = positional("n");
        assert_eq!(n[0].ty, Ty::named(id(&strings, "int")));
        assert_eq!(n[1].ty, Ty::named(id(&strings, "bool")));
    }

    /// An old-style function-typed alias (`typedef fx(x, );`, no `=`)
    /// captures its right-hand face as the synthesized first-class
    /// [`Ty::Function`] — the written return type over the formal
    /// columns, an omitted annotation reading `dynamic` (the analyzer
    /// element's face; `typedef fx(x)` IS `dynamic Function(dynamic)`,
    /// #2813). The named-only and optional-positional spellings capture
    /// their own columns, and a generic old-style alias synthesizes with
    /// its own parameter riding the columns as a bare leaf (the
    /// use-site instantiation substitutes it — `fg<int>` reads
    /// `dynamic Function(int)`, #2848).
    #[test]
    fn old_style_typedef_captures_the_synthesized_function_shape() {
        let strings = StringTable::new();
        let elements = build(
            "typedef fx(x, ); \
             typedef fz({z,}); \
             typedef int fi(int i, ); \
             typedef fg<T>(T x); \
             typedef fm = void Function(int);",
            &strings,
        );
        let rendered = |name: &str| {
            elements
                .decl(id(&strings, name))
                .unwrap()
                .var_ty
                .render(&strings, elements.type_args())
        };
        // No written column anywhere: `dynamic Function(dynamic)`.
        assert_eq!(rendered("fx"), "dynamic Function(dynamic)");
        // A named-only list keeps its column on the named side.
        assert_eq!(rendered("fz"), "dynamic Function({dynamic z})");
        // A written return and formal ride as captured.
        assert_eq!(rendered("fi"), "int Function(int)");
        // A generic old-style alias keeps its parameter as the column leaf.
        assert_eq!(rendered("fg"), "dynamic Function(T)");
        // The modern `=` arm is untouched: the RHS as armed.
        assert_eq!(rendered("fm"), "void Function(int)");
    }

    /// Generic function-type annotations capture the written shape the
    /// same way: `void Function(num) f` folds through
    /// `end_function_type`'s arm — the `Function` head fires no type
    /// event, so the arming comes from the sealed level, and the shape
    /// carries the written return type and formal columns. The next
    /// ordinary formal keeps its own written type, and the named section
    /// captures identically.
    #[test]
    fn generic_function_type_formals_capture_the_written_shape() {
        let strings = StringTable::new();
        let elements = build(
            "void h(void Function(num) f, bool ok) {} \
             void k(int Function() g) {} \
             void m({void Function({int x})? cb}) {}",
            &strings,
        );
        let positional = |name: &str| {
            elements
                .decl(id(&strings, name))
                .expect(name)
                .formals
                .as_deref()
                .expect("formals")
                .positional
                .to_vec()
        };
        let h = positional("h");
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].name, id(&strings, "f"));
        assert_eq!(
            h[0].ty.render(&strings, elements.type_args()),
            "void Function(num)"
        );
        assert_eq!(h[1].ty, Ty::named(id(&strings, "bool")));
        // An empty nested group is the reserved shape's identity
        // (`dynamic Function()`).
        let k = positional("k");
        assert_eq!(
            k[0].ty.render(&strings, elements.type_args()),
            "int Function()"
        );
        let named = elements
            .decl(id(&strings, "m"))
            .expect("m")
            .formals
            .as_deref()
            .expect("formals")
            .named
            .to_vec();
        assert_eq!(named[0].name, id(&strings, "cb"));
        assert_eq!(
            named[0].ty.render(&strings, elements.type_args()),
            "void Function({int x})?"
        );
    }

    /// The function-typed-formal capture's golden pins (the collector
    /// capture-order audit's five shapes), each self-contained so a
    /// capture rewrite cannot silently regress the fold order. Pins 1-2
    /// discriminate the nesting chain (a nested formal's shape folds into
    /// the outer shape's column, never replaces it), pins 3-5 guard the
    /// boundary faces (a body closure must not retrofit the closed table;
    /// a `List<int>?` return rides the shape; the modern annotation and
    /// the untyped follower keep their own faces).
    #[test]
    fn function_typed_formal_shape_golden_pins() {
        let strings = StringTable::new();
        let elements = build(
            "void h(void cb(int inner), bool ok) {} \
             void f(void cb(void inner2(int z))) {} \
             void g(void cb(int x)) { [1].map((int y) => y); } \
             void k(List<int>? g()) {} \
             void m(void Function(num) p, q) {}",
            &strings,
        );
        let positional = |name: &str| {
            elements
                .decl(id(&strings, name))
                .unwrap_or_else(|| panic!("decl {name}"))
                .formals
                .as_deref()
                .unwrap_or_else(|| panic!("formals {name}"))
                .positional
                .to_vec()
        };
        let render = |ty: Ty| ty.render(&strings, elements.type_args());
        // Pin 1 — single level: `cb` carries the whole written shape, the
        // follower keeps its own type, and the nested `inner` folds into
        // the shape's column.
        let h = positional("h");
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].name, id(&strings, "cb"));
        assert_eq!(render(h[0].ty), "void Function(int)");
        assert_eq!(h[1].name, id(&strings, "ok"));
        assert_eq!(h[1].ty, Ty::named(id(&strings, "bool")));
        // Pin 2 — two-level nesting: the inner shape folds into the outer
        // shape's formal column.
        let f = positional("f");
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].name, id(&strings, "cb"));
        assert_eq!(render(f[0].ty), "void Function(void Function(int))");
        // Pin 3 — body closure: the table closed at `g`'s own `)`; the
        // closure's `(int y)` arms at depth 0 afterwards and must not
        // retrofit or extend it.
        let g = positional("g");
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].name, id(&strings, "cb"));
        assert_eq!(render(g[0].ty), "void Function(int)");
        // Pin 4 — the `List<int>?` return type rides the shape (the `?`
        // stays on the return).
        let k = positional("k");
        assert_eq!(k.len(), 1);
        assert_eq!(k[0].name, id(&strings, "g"));
        assert_eq!(render(k[0].ty), "List<int>? Function()");
        // Pin 5 — the modern `void Function(num)` annotation folds the
        // same; the untyped follower `q` has no written type and stays
        // `Unknown`.
        let m = positional("m");
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].name, id(&strings, "p"));
        assert_eq!(render(m[0].ty), "void Function(num)");
        assert_eq!(m[1].name, id(&strings, "q"));
        assert_eq!(m[1].ty, Ty::UNKNOWN);
    }

    /// #591 capture-half discriminator: the typed-return × plain-method
    /// shape behind the `undefined_member_matrix` corpus miss must carry the
    /// depth-0 formal table, exactly like the `void`-return and no-return
    /// neighbors (the diagnoser's named-argument membership test reads
    /// `MemberEntry::formals` verbatim).
    ///
    /// The control arms isolate the losing event should the typed arm miss:
    /// `void m(...)` fires `handle_void_keyword` (no type-reference
    /// identifier event), `plain(...)` fires `handle_no_type`, while
    /// `int m(...)` fires the head's `handle_identifier(TypeReference)` +
    /// `handle_type` pair before the name.
    #[test]
    fn typed_return_method_captures_formals() {
        let strings = StringTable::new();
        let elements = build(
            "class C { \
               int m(int a) => a; \
               void v(int b) {} \
               plain(int c) {} \
             }",
            &strings,
        );
        let member = |name: &str| {
            elements
                .container(id(&strings, "C"))
                .unwrap()
                .members
                .get(&id(&strings, name))
                .map(|entry| (entry.kind, entry.formals.as_deref()))
        };
        let (kind, formals) = member("m").expect("typed-return m captured");
        assert_eq!(kind, MemberKind::Method);
        let formals = formals.expect("typed-return m formals captured");
        assert_eq!(formals.positional.len(), 1);
        assert_eq!(formals.positional[0].name, id(&strings, "a"));
        let (kind, formals) = member("v").expect("void-return v captured");
        assert_eq!(kind, MemberKind::Method);
        assert!(formals.is_some(), "void-return control");
        let (kind, formals) = member("plain").expect("no-return plain captured");
        assert_eq!(kind, MemberKind::Method);
        assert!(formals.is_some(), "no-return control");
    }

    /// #3128: `operator==` captures its honest signature like every other
    /// operator — `kind=Method`, the depth-0 formals, and the written return
    /// annotation. The `==` name token is the operator spelling (no
    /// `MethodDeclaration` identifier event), so the return annotation
    /// latches through the operator-spelling arm at `begin_formal_parameters`
    /// — never `formals=None` (which would force `override_broken`'s
    /// `(None, Some)` suppress) and never `return_ty` reading the `extends`
    /// clause's armed type. The `+`/`[]=` controls pin the shared latch.
    #[test]
    fn operator_eq_captures_honest_signature() {
        let strings = StringTable::new();
        let elements = build(
            "class A { \
               bool operator ==(Object o) => true; \
             } \
             class B extends A { \
               bool operator ==(B o) => true; \
               num operator +(num o) => o; \
               void operator []=(int i, String s) {} \
             }",
            &strings,
        );
        let member = |class_name: &str, name: &str| {
            elements
                .container(id(&strings, class_name))
                .expect(class_name)
                .members
                .get(&id(&strings, name))
                .unwrap_or_else(|| panic!("member {class_name}.{name}"))
        };
        let eq = member("B", "==");
        assert_eq!(eq.kind, MemberKind::Method);
        assert_eq!(eq.return_ty, Ty::named(id(&strings, "bool")));
        let formals = eq.formals.as_deref().expect("== formals captured");
        assert_eq!(formals.positional.len(), 1);
        assert_eq!(formals.positional[0].name, id(&strings, "o"));
        assert_eq!(formals.positional[0].ty, Ty::named(id(&strings, "B")));
        // The super's `==` captures identically — `Object` param, `bool`
        // return — so the override face has both honest signatures.
        let a_eq = member("A", "==");
        assert_eq!(a_eq.return_ty, Ty::named(id(&strings, "bool")));
        let a_formals = a_eq.formals.as_deref().expect("A.== formals");
        assert_eq!(
            a_formals.positional[0].ty,
            Ty::named(id(&strings, "Object"))
        );
        // Controls: `+`/`[]=` carry their own signatures.
        let plus = member("B", "+");
        assert_eq!(plus.return_ty, Ty::named(id(&strings, "num")));
        assert_eq!(
            plus.formals.as_deref().unwrap().positional[0].ty,
            Ty::named(id(&strings, "num"))
        );
        let idx = member("B", "[]=");
        assert_eq!(idx.return_ty, Ty::Void);
        assert_eq!(idx.formals.as_deref().unwrap().positional.len(), 2);
    }

    /// Type-parameter counts per declaration, from the depth-1 group only:
    /// containers, generic methods, generic functions, typedefs; body
    /// declarations never clobber a header count.
    #[test]
    fn captures_type_param_counts() {
        let strings = StringTable::new();
        let elements = build(
            "class C<T, U> { void m<V>() {} } \
             enum E<X> { a; } \
             void fnTop<Y>() {} \
             typedef Alias<Z> = void Function(); \
             void outer<W>() { int inner<Q>() => 1; }",
            &strings,
        );
        assert_eq!(
            elements.container(id(&strings, "C")).unwrap().type_params,
            2
        );
        let m = elements
            .container(id(&strings, "C"))
            .unwrap()
            .members
            .get(&id(&strings, "m"))
            .unwrap();
        assert_eq!(m.type_params, 1);
        assert_eq!(
            elements.container(id(&strings, "E")).unwrap().type_params,
            1
        );
        assert_eq!(elements.decl(id(&strings, "fnTop")).unwrap().type_params, 1);
        assert_eq!(elements.decl(id(&strings, "Alias")).unwrap().type_params, 1);
        // The local function's group must not clobber the outer count.
        assert_eq!(elements.decl(id(&strings, "outer")).unwrap().type_params, 1);
    }

    /// Declared types: top-level variables, return types (functions,
    /// getters), and the nullable flag.
    #[test]
    fn captures_declared_types() {
        let strings = StringTable::new();
        let elements = build(
            "int top = 0; \
             int? topNull; \
             C make() => C(); \
             C? makeNull() => null; \
             void nothing() {} \
             int get gTop => 1; \
             class C { int? get gNull => null; }",
            &strings,
        );
        let decl = |name: &str| elements.decl(id(&strings, name)).unwrap();
        assert_eq!(decl("top").var_ty, Ty::named(id(&strings, "int")));
        assert_eq!(
            decl("topNull").var_ty,
            Ty::Named {
                name: id(&strings, "int"),
                nullable: true,
                args: ArgListId::EMPTY,
            }
        );
        assert_eq!(decl("make").return_ty, Ty::named(id(&strings, "C")));
        assert_eq!(
            decl("makeNull").return_ty,
            Ty::Named {
                name: id(&strings, "C"),
                nullable: true,
                args: ArgListId::EMPTY,
            }
        );
        assert_eq!(decl("nothing").return_ty, Ty::Void);
        assert_eq!(decl("gTop").return_ty, Ty::named(id(&strings, "int")));
        let g = elements
            .container(id(&strings, "C"))
            .unwrap()
            .members
            .get(&id(&strings, "gNull"))
            .unwrap();
        assert_eq!(
            g.return_ty,
            Ty::Named {
                name: id(&strings, "int"),
                nullable: true,
                args: ArgListId::EMPTY,
            }
        );
    }

    /// A function-typed RETURN annotation must not consume the
    /// executable's depth-0 formals attach: `int Function() topFn(int x)`
    /// parses the annotation's empty `()` before the name, and the real
    /// parameter list that follows keeps the slot (first-wins would
    /// otherwise record zero formals and misreport every call's arity).
    #[test]
    fn fn_typed_return_annotation_keeps_real_formals() {
        let strings = StringTable::new();
        let elements = build(
            "int Function() topFn(Task task, int sched) => f; \
             void f() {} \
             class Task {} \
             class C { \
               void Function() m(Task task, int sched) => f; \
               int Function()? n([int opt = 1]) => null; \
               int Function() field = f; \
               void body() { \
                 int Function(int inner) local = f; \
               } \
             }",
            &strings,
        );
        let names = |formals: &Option<Box<Formals>>| -> Vec<String> {
            formals
                .as_ref()
                .map(|f| {
                    f.positional
                        .iter()
                        .chain(f.named.iter())
                        .map(|formal| strings.resolve(formal.name).to_string())
                        .collect()
                })
                .unwrap_or_default()
        };
        let top = elements.decl(id(&strings, "topFn")).expect("topFn");
        assert_eq!(names(&top.formals), ["task", "sched"]);
        let members = &elements.container(id(&strings, "C")).unwrap().members;
        let m = members.get(&id(&strings, "m")).expect("m");
        assert_eq!(names(&m.formals), ["task", "sched"]);
        let n = members.get(&id(&strings, "n")).expect("n");
        assert_eq!(names(&n.formals), ["opt"]);
        // Field and body-local function types leave no stale formals
        // behind for the next executable's attach.
        let body = members.get(&id(&strings, "body")).expect("body");
        assert_eq!(names(&body.formals), Vec::<String>::new());
    }

    /// Declaration-arity violations: the operator parameter count table,
    /// including the minus special case. Setters exercise the parse tier's
    /// ownership (their shapes carry no capture-time entry).
    #[test]
    fn captures_arity_violations() {
        let strings = StringTable::new();
        let elements = build(
            "class C { \
               int operator +(int o, int p) => 1; \
               int operator ~(int o) => 1; \
               int operator [](int i, int j) => 1; \
               C operator -(int o, int p) => C(); \
               set bad(int a, int b) {} \
               set namedOnly({int a = 1}) {} \
               set ok(int v) {} \
               int operator [](int i) => 1; \
             } \
             set topBad([int a = 1]) {}",
            &strings,
        );
        let vs: Vec<ArityViolation> = elements
            .arity_violations()
            .iter()
            .map(|a| a.violation)
            .collect();
        assert_eq!(vs.len(), 4, "{vs:?}");
        assert!(vs.contains(&ArityViolation::Operator {
            name: id(&strings, "+"),
            expected: 1,
            found: 2,
        }));
        assert!(vs.contains(&ArityViolation::Operator {
            name: id(&strings, "~"),
            expected: 0,
            found: 1,
        }));
        assert!(vs.contains(&ArityViolation::Operator {
            name: id(&strings, "[]"),
            expected: 1,
            found: 2,
        }));
        assert!(vs.contains(&ArityViolation::OperatorMinus { found: 2 }));
        // Setters carry no capture-time entry: the parse tier reports the
        // `wrong_number_of_parameters_for_setter` row at the name (upstream
        // Dart SDK source, pkg/analyzer/lib/src/fasta/ast_builder.dart
        // :6464-6495), and a log entry here would double it in the merged
        // report — every violating shape (`(a, b)`, `([a])`, `({a})`, `()`)
        // reaches the parse gate, so the log stays operator-only.
        assert!(
            vs.iter().all(|v| !matches!(v, ArityViolation::Setter)),
            "{vs:?}"
        );
    }

    /// Unnamed extensions keep no top-level name; named and unnamed
    /// extensions both produce one application face each, carrying the `on`
    /// type (the applicability anchor) and the members under their lookup
    /// spellings, static bit preserved.
    #[test]
    fn captures_extension_application_faces() {
        fn face_member<'a>(
            face: &'a crate::model::ExtensionFace,
            name: &str,
            strings: &StringTable,
        ) -> Option<&'a crate::model::MemberEntry> {
            face.members.get(&id(strings, name))
        }
        let strings = StringTable::new();
        let elements = build(
            "extension Named on int { void nm() {} static int ns = 0; } \
             extension on String { int get ue => 1; }",
            &strings,
        );
        assert_eq!(
            elements.decl(id(&strings, "Named")).map(|d| d.kind),
            Some(MicroKind::Extension)
        );
        let faces = elements.extension_faces();
        assert_eq!(faces.len(), 2, "{faces:?}");
        let named = faces
            .iter()
            .find(|f| f.name == Some(id(&strings, "Named")))
            .expect("named face");
        assert_eq!(named.on_type, Some(id(&strings, "int")));
        assert_eq!(
            face_member(named, "nm", &strings).map(|m| m.kind),
            Some(MemberKind::Method)
        );
        assert_eq!(
            face_member(named, "ns", &strings).map(|m| m.kind),
            Some(MemberKind::Field)
        );
        assert!(face_member(named, "ns", &strings).unwrap().is_static);
        let unnamed = faces
            .iter()
            .find(|f| f.name.is_none())
            .expect("unnamed face");
        assert_eq!(unnamed.on_type, Some(id(&strings, "String")));
        assert_eq!(
            face_member(unnamed, "ue", &strings).map(|m| m.kind),
            Some(MemberKind::Getter)
        );
    }

    /// The `extends` overflow type (`extends A, B`) is residue
    /// (`ast_builder.dart:3972-3982` throws the extras away), never an
    /// `implements` entry — #491 S1, the audit #489 pin shape.
    #[test]
    fn extends_overflow_lands_in_residue() {
        let strings = StringTable::new();
        let elements = build("class A {} class B {} class C extends A, B {}", &strings);
        let c = elements.container(id(&strings, "C")).expect("C");
        assert_eq!(c.superclass, Some(id(&strings, "A")));
        assert!(c.implements_clause.is_empty(), "{:?}", c.implements_clause);
        assert_eq!(c.header_residue.as_ref(), vec![id(&strings, "B")]);
    }

    /// Clause names after their keyword attribute to their clause; the
    /// overflow before it stays residue. A real `implements` clause still
    /// captures when an overflow precedes it.
    #[test]
    fn clause_events_claim_only_their_own_names() {
        let strings = StringTable::new();
        let elements = build(
            "class A {} class B {} class C {} class D {} \
             class E extends A, B with C implements D {}",
            &strings,
        );
        let e = elements.container(id(&strings, "E")).expect("E");
        assert_eq!(e.superclass, Some(id(&strings, "A")));
        assert_eq!(e.with_clause.as_ref(), vec![id(&strings, "C")]);
        assert_eq!(e.implements_clause.as_ref(), vec![id(&strings, "D")]);
        assert_eq!(e.header_residue.as_ref(), vec![id(&strings, "B")]);
    }

    /// Prefixed clause names keep the continuation (`implements p.A`
    /// buffers `A`, the model's bare-name convention — the same discipline
    /// as the qualified extends head). The prefix token fires
    /// `PrefixedTypeReference`, which the collector never routed, and the
    /// continuation was super-window-only — every with/implements/on face
    /// lost the prefixed entry entirely.
    #[test]
    fn prefixed_clause_names_keep_the_continuation() {
        let strings = StringTable::new();
        let elements = build(
            "class T {} mixin M {} class A {} \
             class C extends p.S implements p.A {} \
             class W with p.M implements p.A {} \
             mixin N on p.T implements p.A {} \
             enum E with p.M implements p.A { one }",
            &strings,
        );
        let c = elements.container(id(&strings, "C")).expect("C");
        assert_eq!(c.superclass, Some(id(&strings, "S")));
        assert_eq!(c.implements_clause.as_ref(), vec![id(&strings, "A")]);
        let w = elements.container(id(&strings, "W")).expect("W");
        assert_eq!(w.with_clause.as_ref(), vec![id(&strings, "M")]);
        assert_eq!(w.implements_clause.as_ref(), vec![id(&strings, "A")]);
        let n = elements.container(id(&strings, "N")).expect("N");
        assert_eq!(n.on_clause.as_ref(), vec![id(&strings, "T")]);
        assert_eq!(n.implements_clause.as_ref(), vec![id(&strings, "A")]);
        let e = elements.container(id(&strings, "E")).expect("E");
        assert_eq!(e.with_clause.as_ref(), vec![id(&strings, "M")]);
        assert_eq!(e.implements_clause.as_ref(), vec![id(&strings, "A")]);
    }

    /// A named mixin application's `with p.M` cannot steal the head's
    /// super slot: the head `S` latched first, so the qualified with-name
    /// buffers into the with clause (the continuation used to overwrite
    /// the candidate unconditionally, leaving superclass = M and an empty
    /// with clause).
    #[test]
    fn prefixed_with_name_keeps_the_mixin_application_head() {
        let strings = StringTable::new();
        let elements = build("class S {} mixin M {} class C = S with p.M;", &strings);
        let c = elements.container(id(&strings, "C")).expect("C");
        assert_eq!(c.superclass, Some(id(&strings, "S")));
        assert_eq!(c.with_clause.as_ref(), vec![id(&strings, "M")]);
    }

    /// Generic clause types keep only their head names: identifiers inside
    /// a clause type's argument list are argument positions, not clause
    /// faces (`implements List<int>` buffers exactly [List], nested
    /// `Map<K, V>` arguments at any depth stay out). The arguments used to
    /// join the clause buffer as extra entries and the clause events'
    /// trailing-count claim then picked the wrong tail.
    #[test]
    fn generic_clause_types_keep_only_their_heads() {
        let strings = StringTable::new();
        let elements = build(
            "class C implements List<int> {} \
             class W with M<A>, N<Map<K, V>> {} \
             mixin Mx on p.T<R> {}",
            &strings,
        );
        let c = elements.container(id(&strings, "C")).expect("C");
        assert_eq!(c.implements_clause.as_ref(), vec![id(&strings, "List")]);
        assert!(c.header_residue.is_empty(), "{:?}", c.header_residue);
        let w = elements.container(id(&strings, "W")).expect("W");
        assert_eq!(
            w.with_clause.as_ref(),
            vec![id(&strings, "M"), id(&strings, "N")]
        );
        assert!(w.header_residue.is_empty(), "{:?}", w.header_residue);
        let mx = elements.container(id(&strings, "Mx")).expect("Mx");
        assert_eq!(mx.on_clause.as_ref(), vec![id(&strings, "T")]);
        assert!(mx.header_residue.is_empty(), "{:?}", mx.header_residue);
    }

    /// The `extends` head still latches the head name only: `extends S<T>`
    /// keeps superclass = S with the argument staying out of the clause
    /// window entirely (no residue — the argument used to fall through the
    /// occupied super slot into the clause buffer).
    #[test]
    fn generic_extends_head_latches_only_the_head() {
        let strings = StringTable::new();
        let elements = build("class C extends S<T> {}", &strings);
        let c = elements.container(id(&strings, "C")).expect("C");
        assert_eq!(c.superclass, Some(id(&strings, "S")));
        assert!(c.with_clause.is_empty());
        assert!(c.implements_clause.is_empty());
        assert!(c.header_residue.is_empty(), "{:?}", c.header_residue);
    }

    /// An extension's `on` type latches through the continuation for
    /// qualified references (`on p.T` keeps `T`).
    #[test]
    fn extension_on_type_prefers_the_continuation() {
        let strings = StringTable::new();
        let elements = build("class T {} extension E on p.T { void m() {} }", &strings);
        let faces = elements.extension_faces();
        assert_eq!(faces.len(), 1);
        assert_eq!(faces[0].on_type, Some(id(&strings, "T")));
    }

    /// The extension type's primary-constructor formals are the
    /// representation-field capture; the representation field also joins
    /// the member face (the oracle resolves `e.x` against it), while the
    /// body's own members stay out of `primary_formals`.
    #[test]
    fn extension_type_captures_representation_formals() {
        let strings = StringTable::new();
        let elements = build("extension type E(int x) { void m(String y) {} }", &strings);
        let e = elements.container(id(&strings, "E")).expect("E");
        assert_eq!(e.primary_formals.len(), 1, "{:?}", e.primary_formals);
        let rep = &e.primary_formals[0];
        assert_eq!(rep.formal.name, id(&strings, "x"));
        assert_eq!(rep.formal.ty, Ty::named(id(&strings, "int")));
        assert!(e.members.contains_key(&id(&strings, "m")));
        assert!(e.members.contains_key(&id(&strings, "x")));
    }

    /// Constructor formals join the container facts under their lookup
    /// spellings — the selector for a named constructor, the container's
    /// own name for the unnamed face (the spellings creation invocations
    /// mark as given: the folded `Created` head row keeps the class name,
    /// a `C.named()` send keeps the member row `named`). One optional
    /// section per list (the grammar allows `[...]` or `{...}`, never
    /// both), so the named-group shape rides a third constructor.
    #[test]
    fn constructor_formals_carry_both_lookup_spellings() {
        let strings = StringTable::new();
        let elements = build(
            "class C { C.named(int w, [int x = 0]) {} C([int y = 1]) {} \
             C.other({int z = 2}) {} }",
            &strings,
        );
        let container = elements.container(id(&strings, "C")).expect("C");
        let diagnostics = |container: &crate::model::Container| {
            container
                .ctor_formals
                .keys()
                .map(|k| strings.resolve(*k).to_owned())
                .collect::<Vec<_>>()
        };
        let named = container
            .ctor_formals
            .get(&id(&strings, "named"))
            .unwrap_or_else(|| panic!("named selector key: {:?}", diagnostics(container)));
        assert_eq!(named.positional.len(), 2);
        assert!(named.positional[0].required);
        assert_eq!(named.positional[0].name, id(&strings, "w"));
        assert!(!named.positional[1].required);
        assert_eq!(named.positional[1].name, id(&strings, "x"));
        assert_eq!(named.positional[1].ty, Ty::named(id(&strings, "int")));
        let unnamed = container
            .ctor_formals
            .get(&id(&strings, "C"))
            .unwrap_or_else(|| panic!("class-name key: {:?}", diagnostics(container)));
        assert_eq!(unnamed.positional.len(), 1);
        assert!(!unnamed.positional[0].required);
        assert_eq!(unnamed.positional[0].name, id(&strings, "y"));
        let other = container
            .ctor_formals
            .get(&id(&strings, "other"))
            .unwrap_or_else(|| panic!("other selector key: {:?}", diagnostics(container)));
        assert_eq!(other.positional.len(), 0);
        assert_eq!(other.named.len(), 1);
        assert!(!other.named[0].required);
        assert_eq!(other.named[0].name, id(&strings, "z"));
    }

    /// The written-type capture feeds the pool (#728): a generic formal's
    /// declared type rides a non-empty slot (`List<T>` keeps its argument,
    /// a type parameter stays argument-less inside it), and the `?`
    /// projection lands on the annotated root. The reference pool interns
    /// the same lists manually — slot equality across the two pools pins
    /// the capture's numbering.
    #[test]
    fn declared_types_intern_their_arguments() {
        let strings = StringTable::new();
        let elements = build("class C<T> { List<T> f; List<int>? g; }", &strings);
        let member = |name: &str| {
            elements
                .container(id(&strings, "C"))
                .expect("C")
                .members
                .get(&id(&strings, name))
                .unwrap_or_else(|| panic!("member {name}"))
                .var_ty
        };
        let (list, t, int) = (id(&strings, "List"), id(&strings, "T"), id(&strings, "int"));
        let mut reference = crate::model::ArgPool::default();
        let list_t = reference.named(list, false, &[Ty::named(t)]);
        let list_int_q = reference.named(list, true, &[Ty::named(int)]);
        assert_eq!(member("f"), list_t, "`List<T>` rides a non-empty slot");
        assert_eq!(member("g"), list_int_q, "the `?` projects on the root");
        assert_eq!(elements.type_args().len(), 2);
    }

    /// Nested arguments intern bottom-up (model.rs:243-246): the inner
    /// `List<int>` takes its slot before the outer `List<List<int>>`, in
    /// left-to-right source order — the capture order the warm/cold
    /// byte-equality discipline keys on. A capture that interned the
    /// outer list first would number the slots in the other order and
    /// fail the cross-pool equality below.
    #[test]
    fn nested_arguments_intern_inner_first() {
        let strings = StringTable::new();
        let elements = build("class C { List<List<int>> f; }", &strings);
        let (list, int) = (id(&strings, "List"), id(&strings, "int"));
        let f = elements
            .container(id(&strings, "C"))
            .expect("C")
            .members
            .get(&id(&strings, "f"))
            .expect("f")
            .var_ty;
        let mut reference = crate::model::ArgPool::default();
        let inner = reference.named(list, false, &[Ty::named(int)]);
        let outer = reference.named(list, false, &[inner]);
        assert_eq!(f, outer);
        assert_eq!(elements.type_args().len(), 2);
        assert_eq!(f.render(&strings, elements.type_args()), "List<List<int>>");
    }

    /// A function type inside an argument list nests as a first-class
    /// column: the declared type carries the argument it was written
    /// with, and the shape interns exactly once.
    #[test]
    fn function_type_arguments_stay_nested() {
        let strings = StringTable::new();
        let elements = build("class C { Map<String, void Function()> f; }", &strings);
        let f = elements
            .container(id(&strings, "C"))
            .expect("C")
            .members
            .get(&id(&strings, "f"))
            .expect("f")
            .var_ty;
        assert_eq!(
            f.render(&strings, elements.type_args()),
            "Map<String, void Function()>"
        );
        // One interned entry: the argument list (the function shape
        // interns in the pool's function column).
        assert_eq!(elements.type_args().len(), 1);
    }

    /// Only declarations intern: an `is`/`as` type inside a body arms a
    /// capture like any annotation, but no declaration ever consumes it —
    /// the pool must come out empty (capture-immutable after `collect`,
    /// never fed by body noise).
    #[test]
    fn body_annotations_never_intern() {
        let strings = StringTable::new();
        let elements = build(
            "class C { int f; } \
             void m() { var x = y as List<int>; if (x is Map<String, int>) print(x); } \
             String top = '';",
            &strings,
        );
        assert!(
            elements.type_args().is_empty(),
            "body type arguments must not intern"
        );
        assert_eq!(
            elements.decl(id(&strings, "top")).expect("top").var_ty,
            Ty::named(id(&strings, "String"))
        );
    }

    /// The declaration's metadata lands in the container face, name-level,
    /// for every container kind; the span is `@` through the name's last
    /// segment (the official annotation-anchored report position) and a
    /// qualified spelling interns dot-joined (#705).
    #[test]
    fn container_annotations_capture_name_and_span() {
        let strings = StringTable::new();
        let elements = build(
            "@sealed class C {}\n@x.y mixin M {}\n@literal enum E { e }\n",
            &strings,
        );
        let annotations_of = |name: &str| {
            elements
                .container(id(&strings, name))
                .expect(name)
                .annotations
                .to_vec()
        };
        let class = annotations_of("C");
        assert_eq!(class.len(), 1);
        assert_eq!(class[0].name, id(&strings, "sealed"));
        assert_eq!(class[0].range.offset, 0);
        assert_eq!(class[0].range.length, 7);
        let mixin = annotations_of("M");
        assert_eq!(mixin.len(), 1);
        assert_eq!(mixin[0].name, id(&strings, "x.y"));
        assert_eq!(mixin[0].range.offset, 19);
        assert_eq!(mixin[0].range.length, 4);
        let enum_ = annotations_of("E");
        assert_eq!(enum_.len(), 1);
        assert_eq!(enum_[0].name, id(&strings, "literal"));
        assert_eq!(enum_[0].range.offset, 35);
        assert_eq!(enum_[0].range.length, 8);
    }

    /// A member's metadata is not the container face: the class carrying
    /// it and the next declaration both stay clean — but the member entry
    /// itself now claims the star (the #1637 substrate). A member star
    /// reaches [`MemberEntry`] and only [`MemberEntry`].
    #[test]
    fn member_annotations_never_reach_containers() {
        let strings = StringTable::new();
        let elements = build("class A { @override void m() {} }\nclass B {}", &strings);
        for name in ["A", "B"] {
            let container = elements.container(id(&strings, name)).expect(name);
            assert!(container.annotations.is_empty(), "{name}");
        }
        let a = elements.container(id(&strings, "A")).expect("A");
        let m = a.members.get(&id(&strings, "m")).expect("m");
        assert_eq!(m.annotations.len(), 1);
        assert_eq!(m.annotations[0].name, id(&strings, "override"));
        assert_eq!(m.annotations[0].range.offset, 10);
    }

    /// Every member kind claims its own star: methods at `begin_method`,
    /// each enum constant at its name, and a field group's star rides
    /// every group member (`@meta int a, b;` annotates both). A
    /// body-local star (a local declaration's metadata) never leaks into
    /// the next member.
    #[test]
    fn member_annotations_claim_into_member_entries() {
        let strings = StringTable::new();
        let elements = build(
            "enum E { @v1 a, @v2 b }\n\
             class C {\n\
             @m1 int x, y;\n\
             @m2 void m() { @local var q = 0; }\n\
             int clean = 0;\n\
             }",
            &strings,
        );
        let e = elements.container(id(&strings, "E")).expect("E");
        let names = ["a", "b"];
        for (constant, star) in names.iter().zip(["v1", "v2"]) {
            let entry = e.members.get(&id(&strings, constant)).expect(constant);
            assert_eq!(entry.annotations.len(), 1, "{constant}");
            assert_eq!(entry.annotations[0].name, id(&strings, star));
        }
        let c = elements.container(id(&strings, "C")).expect("C");
        // The group star rides both group members; the unannotated
        // `clean` stays clean.
        for name in ["x", "y"] {
            let entry = c.members.get(&id(&strings, name)).expect(name);
            assert_eq!(entry.annotations.len(), 1, "{name}");
            assert_eq!(entry.annotations[0].name, id(&strings, "m1"));
        }
        let m = c.members.get(&id(&strings, "m")).expect("m");
        assert_eq!(m.annotations.len(), 1);
        assert_eq!(m.annotations[0].name, id(&strings, "m2"));
        let clean = c.members.get(&id(&strings, "clean")).expect("clean");
        assert!(clean.annotations.is_empty(), "body-local star dropped");
    }

    /// The `covariant` modifier rides the `end_formal_parameter` seam into
    /// the captured rows (positional and named tables), and an extension
    /// type's representation formal captures the same bit.
    #[test]
    fn formal_covariant_bit_rounds_the_seam() {
        let strings = StringTable::new();
        let elements = build(
            "class C {\n\
             void m(covariant int a, int b, {covariant int n = 1, int o}) {}\n\
             }\n\
             extension type E(covariant final int r) {}",
            &strings,
        );
        let c = elements.container(id(&strings, "C")).expect("C");
        let formals = c
            .members
            .get(&id(&strings, "m"))
            .expect("m")
            .formals
            .as_deref()
            .expect("m's formal table");
        let covariant = |name: &str| {
            formals
                .named_formal(id(&strings, name))
                .or_else(|| {
                    formals
                        .positional
                        .iter()
                        .find(|f| f.name == id(&strings, name))
                })
                .map_or_else(|| panic!("formal {name}"), |f| f.covariant)
        };
        assert!(covariant("a"), "written covariant captures true");
        assert!(!covariant("b"), "unmodified formal stays false");
        assert!(covariant("n"), "a named formal captures the bit too");
        assert!(!covariant("o"));
        let e = elements.container(id(&strings, "E")).expect("E");
        assert!(e.primary_formals[0].formal.covariant);
    }

    /// A default value interns the initializer's verbatim source text
    /// (`=`/`:` separator outside the slice); a formal without one answers
    /// `None` — including the extension-type representation formal.
    #[test]
    fn formal_default_value_interns_the_written_text() {
        let strings = StringTable::new();
        let source = "void f({int x = 3, int y = 1 + 2, int z}) {}\n\
                      void g([int w = 4]) {}\n\
                      extension type E(int r) {}";
        let elements = build(source, &strings);
        let resolve = |text: Option<StringId>| text.map(|at| strings.resolve(at).to_string());
        let formals = elements
            .decl(id(&strings, "f"))
            .and_then(|decl| decl.formals.clone())
            .expect("f's formals");
        let default_of = |name: &str| {
            resolve(
                formals
                    .named_formal(id(&strings, name))
                    .and_then(|row| row.default_value),
            )
        };
        assert_eq!(default_of("x").as_deref(), Some("3"));
        assert_eq!(default_of("y").as_deref(), Some("1 + 2"));
        assert_eq!(default_of("z"), None, "no initializer captures None");
        let g = elements
            .decl(id(&strings, "g"))
            .and_then(|decl| decl.formals.clone())
            .expect("g's formals");
        assert_eq!(
            resolve(g.positional[0].default_value).as_deref(),
            Some("4"),
            "the legacy `:` positional captures too"
        );
        let e = elements.container(id(&strings, "E")).expect("E");
        assert_eq!(e.primary_formals[0].formal.default_value, None);
    }

    /// A non-container declaration claims (and discards) the metadata
    /// preceding it: only the class's own star reaches its face — the
    /// function, typedef, and top-level variable boundaries drop theirs.
    #[test]
    fn non_container_boundaries_drop_their_annotations() {
        let strings = StringTable::new();
        let elements = build(
            "@Deprecated() f() {}\n@x typedef T = int;\n@y const z = 1;\n@sealed class C {}",
            &strings,
        );
        let c = elements.container(id(&strings, "C")).expect("C");
        assert_eq!(c.annotations.len(), 1);
        assert_eq!(c.annotations[0].name, id(&strings, "sealed"));
    }

    /// Metadata inside a function body (a local declaration's) binds to
    /// nothing and drops with the executable.
    #[test]
    fn body_local_annotations_drop_with_the_function() {
        let strings = StringTable::new();
        let elements = build("void f() { @pragma('x') var q = 1; }\nclass C {}", &strings);
        let c = elements.container(id(&strings, "C")).expect("C");
        assert!(c.annotations.is_empty());
    }

    /// An annotated directive claims its metadata: the import's
    /// `@Deprecated` never reaches the following class.
    #[test]
    fn annotated_directive_drops_its_annotations() {
        let strings = StringTable::new();
        let elements = build("@Deprecated import 'a.dart';\n@sealed class C {}", &strings);
        let c = elements.container(id(&strings, "C")).expect("C");
        assert_eq!(c.annotations.len(), 1);
        assert_eq!(c.annotations[0].name, id(&strings, "sealed"));
    }

    /// The pool-discipline law: a `Ty` slot is canonical only within its
    /// own universe — reading it through another unit's pool fails loudly
    /// (model.rs `ArgPool::get`'s documented panic), never falls back.
    #[test]
    #[should_panic(expected = "index out of bounds")]
    fn a_foreign_slot_read_panics() {
        let owner = StringTable::new();
        let elements = build("class C { List<int> f; }", &owner);
        let other = StringTable::new();
        let foreign = build("class D {}", &other);
        let f = elements
            .container(id(&owner, "C"))
            .expect("C")
            .members
            .get(&id(&owner, "f"))
            .expect("f")
            .var_ty;
        // The foreign pool is empty; the slot indexes out of range.
        let _ = f.render(&owner, foreign.type_args());
    }

    /// A nested declared type round-trips through the persisted payload
    /// (plan T-A acceptance): `of` projects the pool structurally,
    /// `into_elements` re-interns bottom-up, and the restored model equals
    /// the captured one — same `Ty`s, same slots, same display.
    #[test]
    fn nested_declared_type_round_trips_through_the_payload() {
        use crate::persisted::PersistedElements;
        let strings = StringTable::new();
        let elements = build("class C { Map<String, List<int>> f; }", &strings);
        let restored = PersistedElements::of(&elements, &strings).into_elements(&strings);
        let f = |e: &FileElements| {
            e.container(id(&strings, "C"))
                .expect("C")
                .members
                .get(&id(&strings, "f"))
                .expect("f")
                .var_ty
        };
        let (captured, restored_ty) = (f(&elements), f(&restored));
        assert_eq!(captured, restored_ty, "same slots, bottom-up both ways");
        assert_eq!(
            captured.render(&strings, elements.type_args()),
            "Map<String, List<int>>"
        );
        assert_eq!(
            restored_ty.render(&strings, restored.type_args()),
            "Map<String, List<int>>"
        );
        assert_eq!(restored.type_args().len(), 2);
    }

    // ── #3483: the `decls` name claim follows the oracle's
    // `LibraryDeclarations` kind order, not source order ──────────────
    // Upstream adds whole kind lists in a fixed sequence —
    // getters (real + variable-induced) → enums → extensions →
    // extension types → top-level functions → type aliases → mixins →
    // classes — and `_getters[id] ??=` keeps the FIRST add
    // (scope.dart:317-326, :880-885). A cross-kind collision therefore
    // resolves to the earliest TIER, never to the first declaration in
    // the file. The duplicate report stays source-ordered
    // (`checkUnit`'s own first-wins scope, duplicate_definition_verifier
    // .dart:116-342), so the second declaration always reports
    // regardless of which side wins the claim.

    /// `kind` of the name claim winner under `name`.
    fn winner(elements: &FileElements, strings: &StringTable, name: &str) -> MicroKind {
        elements
            .decl(id(strings, name))
            .unwrap_or_else(|| panic!("{name} declares nothing"))
            .kind
    }

    /// The ticket's measured shape: a variable and a mixin share `M` —
    /// the variable's induced getter is added with `library.getters`,
    /// tiers before the mixin list, so `M` resolves to the variable in
    /// either source order (the `illegal_syntax_test` shape where
    /// parser recovery writes `var M` beside `mixin M`).
    #[test]
    fn ticket_3483_variable_beats_mixin_in_either_order() {
        let strings = StringTable::new();
        for source in ["var M = 0; mixin M {}", "mixin M {} var M = 0;"] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "M"),
                MicroKind::TopLevelVar,
                "{source:?}: the getter tier claims ahead of the mixin tier"
            );
        }
    }

    /// The same getter-tier claim against the class tier — the tail of
    /// upstream's addition order.
    #[test]
    fn ticket_3483_variable_beats_class_in_either_order() {
        let strings = StringTable::new();
        for source in ["var C = 0; class C {}", "class C {} var C = 0;"] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "C"),
                MicroKind::TopLevelVar,
                "{source:?}"
            );
        }
    }

    /// Two declarations of one tier keep first-in-file: `??=` within a
    /// single upstream list.
    #[test]
    fn ticket_3483_same_tier_keeps_first_declared() {
        let strings = StringTable::new();
        let elements = build("int x = 0; double x = 1; class D {} class D {}", &strings);
        assert_eq!(winner(&elements, &strings, "x"), MicroKind::TopLevelVar);
        assert_eq!(winner(&elements, &strings, "D"), MicroKind::Class);
        // And the variable's claim still carries the FIRST declarator's
        // type, not the second's — the winner is the first element.
        assert_eq!(
            elements
                .decl(id(&strings, "x"))
                .expect("x")
                .var_ty
                .render(&strings, elements.type_args()),
            "int"
        );
    }

    /// A top-level function claims at `topLevelFunctions` — between the
    /// extension types and the type aliases — so a variable's induced
    /// getter still outranks it, and a function outranks a mixin.
    #[test]
    fn ticket_3483_function_tier() {
        let strings = StringTable::new();
        // Variable outranks the function in either order.
        for source in ["var f = 0; void f() {}", "void f() {} var f = 0;"] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "f"),
                MicroKind::TopLevelVar,
                "{source:?}"
            );
        }
        // The function outranks the mixin in either order.
        for source in ["void g() {} mixin g {}", "mixin g {} void g() {}"] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "g"),
                MicroKind::TopLevelFn,
                "{source:?}"
            );
        }
    }

    /// A real getter joins `library.getters` — the same tier as a
    /// variable's induced getter, ahead of every function and container.
    #[test]
    fn ticket_3483_getter_tier() {
        let strings = StringTable::new();
        // The getter outranks the function in either order (the model
        // tags both `TopLevelFn` — the claim cannot read the tag).
        for source in ["int get h => 0; void h() {}", "void h() {} int get h => 0;"] {
            let elements = build(source, &strings);
            let decl = elements.decl(id(&strings, "h")).expect("h");
            assert_eq!(decl.kind, MicroKind::TopLevelFn, "{source:?}");
            assert!(
                decl.formals.is_none(),
                "{source:?}: the getter's formals-less row is the winner"
            );
        }
        // And the getter outranks a class in either order.
        for source in ["class H {} int get H => 0;", "int get H => 0; class H {}"] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "H"),
                MicroKind::TopLevelFn,
                "{source:?}"
            );
        }
    }

    /// Enum claims at tier 1, ahead of the whole rest — `class E` loses
    /// in either order.
    #[test]
    fn ticket_3483_enum_beats_class() {
        let strings = StringTable::new();
        for source in ["enum E { a } class E {}", "class E {} enum E { a }"] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "E"),
                MicroKind::Enum,
                "{source:?}"
            );
        }
    }

    /// Mixin (tier 6) outranks class (tier 7) — `class C {} mixin C {}`
    /// resolves `C` to the MIXIN element upstream.
    #[test]
    fn ticket_3483_mixin_beats_class() {
        let strings = StringTable::new();
        for source in ["mixin C {} class C {}", "class C {} mixin C {}"] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "C"),
                MicroKind::Mixin,
                "{source:?}"
            );
        }
    }

    /// Type alias (tier 5) outranks mixin and class, loses to enum and
    /// the accessor tier.
    #[test]
    fn ticket_3483_typedef_tier() {
        let strings = StringTable::new();
        for source in ["typedef T = int; class T {}", "class T {} typedef T = int;"] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "T"),
                MicroKind::TypeAlias,
                "{source:?}"
            );
        }
        for source in [
            "enum U { a } typedef U = int;",
            "typedef U = int; enum U { a }",
        ] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "U"),
                MicroKind::Enum,
                "{source:?}"
            );
        }
    }

    /// Extension (tier 2) outranks extension type (tier 3) — upstream
    /// adds `library.extensions` before `library.extensionTypes`.
    #[test]
    fn ticket_3483_extension_beats_extension_type() {
        let strings = StringTable::new();
        for source in [
            "extension X on int {} extension type X(int i) {}",
            "extension type X(int i) {} extension X on int {}",
        ] {
            let elements = build(source, &strings);
            assert_eq!(
                winner(&elements, &strings, "X"),
                MicroKind::Extension,
                "{source:?}"
            );
            let container = elements.container(id(&strings, "X")).expect("X container");
            assert_eq!(
                container.kind,
                ContainerKind::Extension,
                "{source:?}: the containers claim follows the same tiers"
            );
        }
    }

    /// The control: the duplicate REPORT stays source-ordered — the
    /// second declaration reports at ITS name span regardless of which
    /// side wins the claim, so the emission range does not move.
    #[test]
    fn ticket_3483_duplicate_report_stays_at_second_declaration() {
        let strings = StringTable::new();
        // `mixin M` first: `var M` reports at its own name — and the
        // VARIABLE still wins the claim.
        let source = "mixin M {} var M = 0;";
        let elements = build(source, &strings);
        let at = source.find("M = 0").expect("declarator") as u32;
        assert_eq!(elements.duplicates().len(), 1);
        assert_eq!(elements.duplicates()[0].name, id(&strings, "M"));
        assert_eq!(elements.duplicates()[0].range.offset, at);
        assert_eq!(winner(&elements, &strings, "M"), MicroKind::TopLevelVar);
        // `var M` first: `mixin M` reports at ITS name — and the
        // variable keeps the claim.
        let source = "var M = 0; mixin M {}";
        let elements = build(source, &strings);
        let at = source.find("M {}").expect("mixin name") as u32;
        assert_eq!(elements.duplicates().len(), 1);
        assert_eq!(elements.duplicates()[0].range.offset, at);
        assert_eq!(winner(&elements, &strings, "M"), MicroKind::TopLevelVar);
    }
}
