//! Core [`Contract`] type, constructor, accessors, and static helpers.
//!
//! A [`Contract`] wraps a [`RawContract`] with derived state: a stable hash,
//! a children index (populated from the nested tree in `raw.children`), and
//! a requirements index (populated from `raw.requires`). Template
//! interpolation is applied at construction time so that `{{this.*}}`
//! expressions are resolved against the contract's own fields.
//!
//! Contracts are constructed by deserializing from JSON (see the
//! [`serde::Deserialize`] impl) or via [`Contract::build`], which expands
//! variants and aliases. Direct mutation of the underlying raw data is not
//! supported; callers round-trip through JSON if they need to transform a
//! contract. Children are managed through `add_child` / `remove_child` /
//! `add_children`, and requirements are appended with `add_requirement`;
//! these keep the derived state (children tree, requirements index,
//! cached hash) in sync after every mutation.
//!
//! Construction and child mutation are fallible — see [`Error`] — and a
//! mutation that fails leaves the contract as it was.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::OnceLock;

use indexmap::IndexSet;
use serde::de::{self, Deserialize, Deserializer};
use serde::ser::{Serialize, Serializer};
use serde_json::Value;

use crate::children_tree;
use crate::error::Error;
use crate::hash::hash_object;
use crate::index::ContractIndex;
use crate::matcher::{partial_match, version_match};
use crate::template;
use crate::types::{
    Matcher, RawContract, Requirement, Slug, VersionReq, validate_kind, validate_slug,
};
use crate::variants;

/// Validates the identifier fields of a compiled contract.
///
/// `type`, `slug`, `canonicalSlug` and the aliases are the only fields
/// interpolation can invalidate; every other field either takes free text
/// or, like [`Version`](crate::Version), falls back to an identifier for
/// whatever it cannot parse.
fn validate_identifiers(compiled: &Value) -> Result<(), Error> {
    if let Some(kind) = compiled.get("type").and_then(Value::as_str) {
        validate_kind(kind).map_err(|source| Error::InvalidIdentifier {
            field: "type",
            source,
        })?;
    }
    for field in ["slug", "canonicalSlug"] {
        if let Some(slug) = compiled.get(field).and_then(Value::as_str) {
            validate_slug(slug).map_err(|source| Error::InvalidIdentifier { field, source })?;
        }
    }
    for alias in compiled
        .get("aliases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        validate_slug(alias).map_err(|source| Error::InvalidIdentifier {
            field: "alias",
            source,
        })?;
    }

    Ok(())
}

/// Compiled requirements derived from `raw.requires`.
///
/// Each entry in `raw.requires` is registered as strongly typed
/// [`Matcher`] and [`Requirement`] values — simple `Match` entries
/// contribute their inner matcher directly, while `Or` / `Not` entries
/// contribute every inner matcher plus the boolean requirement itself.
/// Both sets deduplicate structurally equal entries, so duplicate
/// `requires` entries collapse to a single stored matcher / requirement.
/// Iteration follows insertion order, so requirement checks report in the
/// order the contract declared them.
#[derive(Debug, Clone, Default)]
struct RequirementsIndex {
    /// Per-type set of registered simple matchers.
    ///
    /// Populated from every `Match` entry in `raw.requires` and from every
    /// inner matcher of an `Or` / `Not` entry. Gives requirement-satisfaction
    /// checks a flat list of matchers per target type without re-walking
    /// the `compiled` set to unwrap boolean operations.
    matchers: HashMap<String, IndexSet<Matcher>>,

    /// Flat set of top-level compiled requirements.
    ///
    /// For simple `Match` entries this holds one requirement per `requires`
    /// entry. For `Or` / `Not` entries it holds one boolean-operation
    /// requirement whose inner matchers are also indexed in `matchers`.
    compiled: IndexSet<Requirement>,
}

/// A versioned *thing* — its identity, the capabilities it provides
/// (`children`) and the ones it needs (`requires`).
///
/// Contracts are built by deserializing a contract JSON document, or with
/// [`Contract::build`] when the document declares variants or aliases that
/// need expanding. `{{this.*}}` expressions in the document are
/// interpolated against the contract's own fields as it is built.
///
/// ```rust
/// use contrato::Contract;
/// use serde_json::json;
///
/// let os = Contract::try_from(json!({
///     "type": "sw.os",
///     "slug": "balenaos",
///     "version": "6.1.2",
///     "children": [
///         { "type": "sw.service", "slug": "balena-engine", "version": "20.10.43" }
///     ]
/// }))?;
///
/// assert_eq!(os.get_reference_string(), "balenaos@6.1.2");
/// assert_eq!(os.get_children_by_type("sw.service").len(), 1);
/// # Ok::<(), contrato::Error>(())
/// ```
#[derive(Clone)]
pub struct Contract {
    /// The raw contract data.
    raw: RawContract,

    /// Lazily computed deterministic hash of `raw`.
    ///
    /// Populated on first call to [`Self::hash`] (or any path that
    /// reaches it — `PartialEq`, `std::hash::Hash`,
    /// [`ContractIndex::insert_all`](crate::index::ContractIndex)). Any
    /// mutation that changes `raw` must invalidate this cell; in
    /// practice [`Self::rebuild_requirements`] (called by
    /// [`Self::rebuild`]) does so for every mutator, so callers only
    /// need to call one of them after touching `raw`.
    hash: OnceLock<String>,

    /// Indexed children contracts, populated from `raw.children` at
    /// construction time and kept in sync via [`Self::rebuild`].
    children: ContractIndex,

    /// Compiled requirements derived from `raw.requires`.
    requirements: RequirementsIndex,
}

/// Construction and core lifecycle.
impl Contract {
    /// Constructs a [`Contract`] from a [`RawContract`].
    ///
    /// Children are loaded from `raw.children`, templates are
    /// interpolated, and the requirements index is rebuilt. The
    /// contract's own hash is **not** computed at this point — it is
    /// populated lazily on first call to [`Self::hash`], so contracts
    /// that are only used for satisfiability checks never pay the
    /// hashing cost.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidIdentifier`] when interpolation resolves
    /// a templated field to an invalid value, and one of
    /// [`Error::OverlappingChildTypes`], [`Error::MissingChildSlug`] or
    /// [`Error::InvalidChildType`] when the children cannot be nested
    /// into a tree. Children are constructed recursively, so an error
    /// from any descendant propagates here.
    pub(crate) fn new(raw: RawContract) -> Result<Self, Error> {
        let mut this = Self {
            raw,
            hash: OnceLock::new(),
            children: ContractIndex::default(),
            requirements: RequirementsIndex::default(),
        };

        // Templates are compiled before the children are extracted so
        // that `{{this.children.*}}` references still resolve against
        // the incoming tree.
        this.compile_templates()?;

        // The tree is moved out instead of cloned: `rebuild` below
        // regenerates `raw.children` from the index, so the incoming
        // tree is discarded either way.
        if let Some(children) = this.raw.body.children.take() {
            let children: Vec<Contract> = children_tree::into_all(children)
                .into_iter()
                .map(Contract::new)
                .collect::<Result<_, _>>()?;
            this.children.insert_all(children)?;
        }

        this.rebuild();
        Ok(this)
    }

    /// Re-resolves this contract's `{{this.*}}` expressions against its
    /// current fields.
    ///
    /// Interpolation already runs when a contract is built; call this
    /// after mutating a contract so placeholders that referenced a
    /// changed field are evaluated again. Repeated calls are safe:
    /// unresolved placeholders stay unresolved, resolved values stay
    /// stable. Children are left alone — each is interpolated against
    /// its own fields.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidIdentifier`] when a templated field now
    /// resolves to an invalid value — for example a `slug` template
    /// pointing at a name that contains a space.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use contrato::Contract;
    /// use serde_json::json;
    ///
    /// let mut contract = Contract::try_from(json!({
    ///     "type": "sw.os",
    ///     "slug": "balenaos",
    ///     "version": "6.1.2",
    ///     "name": "{{this.slug}} v{{this.version}}"
    /// }))?;
    ///
    /// contract.interpolate().unwrap();
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn interpolate(&mut self) -> Result<(), Error> {
        self.compile_templates()?;
        self.rebuild();
        Ok(())
    }

    /// Compiles `{{this.*}}` templates in `raw` in place, leaving derived
    /// state untouched.
    fn compile_templates(&mut self) -> Result<(), Error> {
        // Children are skipped: each is its own contract and resolves
        // `{{this.*}}` against its own fields during its construction.
        let mut blacklist = HashSet::new();
        blacklist.insert("children".to_string());

        let raw_value =
            serde_json::to_value(&self.raw).expect("RawContract must serialize to JSON");
        let compiled = template::compile_contract(&raw_value, &blacklist, None);

        // Validate identifiers before deserialization to surface the appropriate error
        validate_identifiers(&compiled)?;
        self.raw = serde_json::from_value(compiled)
            .expect("a compiled RawContract must deserialize into one");
        Ok(())
    }

    /// Rebuilds derived state from the current children index and
    /// `raw.requires`.
    ///
    /// - Regenerates `raw.children` from the children index. When the
    ///   index is empty, `raw.children` is cleared to `None` so that the
    ///   serialized form stays in sync with the index — important when
    ///   [`Self::remove_child`] empties the index.
    /// - Rebuilds the requirements index and invalidates the hash via
    ///   [`Self::rebuild_requirements`].
    fn rebuild(&mut self) {
        self.raw.body.children = if self.children.is_empty() {
            None
        } else {
            Some(children_tree::build(&self.children))
        };
        self.rebuild_requirements();
    }

    /// Resets and repopulates the requirements index from
    /// `raw.requires`, then invalidates the lazy hash cell, since `raw`
    /// has potentially changed.
    fn rebuild_requirements(&mut self) {
        let mut requirements = RequirementsIndex {
            compiled: IndexSet::with_capacity(self.raw.body.requires.len()),
            ..RequirementsIndex::default()
        };
        for conjunct in &self.raw.body.requires {
            Self::register_requirement(&mut requirements, conjunct);
        }
        self.requirements = requirements;

        // Drop any previously computed hash so the next `hash()` call
        // recomputes against the updated `raw`. `take()` returns the
        // old value without reconstructing the struct field; the
        // discarded `String` is freed in-place.
        let _ = self.hash.take();
    }

    /// Registers a single top-level requirement into the requirements index.
    ///
    /// For a `Match` entry the inner [`Matcher`] is inserted into
    /// `matchers[kind]` (deduplicated by equality) and the whole
    /// requirement is inserted into `compiled`. For an `Or` / `Not` entry
    /// every inner matcher is inserted into `matchers[kind]` so the
    /// satisfaction check can iterate per-type matchers without re-walking
    /// the operation node, and the original `Requirement` is inserted
    /// into `compiled` so boolean semantics are preserved at validation
    /// time.
    ///
    /// Nested boolean operations cannot reach this function: the inner
    /// type of `Or` / `Not` is [`Matcher`], not [`Requirement`], so the
    /// type system rules out `{or: [{or: [...]}]}` shapes at
    /// deserialization.
    fn register_requirement(index: &mut RequirementsIndex, req: &Requirement) {
        match req {
            Requirement::Match(m) => {
                Self::register_matcher(index, m);
            }
            Requirement::Or(items) | Requirement::Not(items) => {
                for m in items {
                    Self::register_matcher(index, m);
                }
            }
        }
        index.compiled.insert(req.clone());
    }

    /// Inserts a single [`Matcher`] into `matchers[kind]`.
    ///
    /// Shared by the `Match` and `Or` / `Not` arms of
    /// [`Self::register_requirement`] so both code paths agree on
    /// deduplication semantics.
    fn register_matcher(index: &mut RequirementsIndex, matcher: &Matcher) {
        let kind = matcher.kind.as_str();
        if let Some(matchers) = index.matchers.get_mut(kind) {
            matchers.insert(matcher.clone());
        } else {
            index
                .matchers
                .insert(kind.to_string(), IndexSet::from_iter([matcher.clone()]));
        }
    }
}

/// Accessors.
impl Contract {
    /// Returns the contract's type string (e.g., `"sw.os"`).
    pub fn get_type(&self) -> &str {
        self.raw.kind.as_str()
    }

    /// Returns the contract's slug, or `None` if absent.
    pub fn get_slug(&self) -> Option<&str> {
        self.raw.body.slug.as_ref().map(Slug::as_str)
    }

    /// Returns the contract's version as a string, or `None` if absent.
    ///
    /// Semver versions are returned in their normalized form; identifier
    /// versions (e.g. `"wheezy"`) are returned as-is.
    pub fn get_version(&self) -> Option<String> {
        self.raw.body.version.as_ref().map(ToString::to_string)
    }

    /// Returns the canonical slug, falling back to the contract's slug.
    ///
    /// Alias contracts generated by [`Contract::build`] set `canonical_slug`
    /// to the original slug; for non-alias contracts this returns the same
    /// value as [`Self::get_slug`].
    pub fn get_canonical_slug(&self) -> Option<&str> {
        self.raw
            .canonical_slug
            .as_ref()
            .map(Slug::as_str)
            .or_else(|| self.get_slug())
    }

    /// Returns the contract's reference string in the form `slug` or
    /// `slug@version` depending on whether a version is present.
    pub fn get_reference_string(&self) -> String {
        let slug = self.get_slug().unwrap_or("");
        match self.get_version() {
            Some(v) => format!("{slug}@{v}"),
            None => slug.to_string(),
        }
    }

    /// Returns an iterator over all slugs this contract can be referenced
    /// by: every alias, followed by its own slug (if any).
    pub fn get_all_slugs(&self) -> impl Iterator<Item = &str> {
        self.raw
            .body
            .aliases
            .iter()
            .map(Slug::as_str)
            .chain(self.get_slug())
    }

    /// Returns `true` if the contract has at least one alias.
    pub fn has_aliases(&self) -> bool {
        !self.raw.body.aliases.is_empty()
    }

    /// Returns the contract's deterministic hash.
    ///
    /// A SHA-256 digest of the contract data, stable across property
    /// reordering and recomputed after any mutation. Two contracts hash
    /// to the same value exactly when they hold the same data.
    ///
    /// ```rust
    /// use contrato::Contract;
    /// use serde_json::json;
    ///
    /// let a = Contract::try_from(json!({ "type": "sw.os", "slug": "debian" }))?;
    /// let b = Contract::try_from(json!({ "slug": "debian", "type": "sw.os" }))?;
    ///
    /// assert_eq!(a.hash(), b.hash());
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn hash(&self) -> &str {
        self.hash.get_or_init(|| {
            let value =
                serde_json::to_value(&self.raw).expect("RawContract must serialize to JSON");
            hash_object(&value)
        })
    }

    /// Returns an iterator over the distinct contract types referenced
    /// by this contract's own `requires` entries.
    ///
    /// Only direct requirements are reported — children are not walked.
    /// Use [`Self::requirement_matchers_for_type`] to get the matchers
    /// behind each type.
    pub fn requirement_types(&self) -> impl Iterator<Item = &str> {
        self.requirements.matchers.keys().map(String::as_str)
    }

    /// Returns an iterator over this contract's simple requirement
    /// matchers targeting `kind`, empty when it requires nothing of
    /// that type.
    ///
    /// Matchers inside an `or` or a `not` are reported alongside plain
    /// ones, without their boolean context — use them to find out *what*
    /// a contract points at, not whether its requirements hold. Feeding
    /// each one to [`Self::find_children`] on a contract that holds
    /// candidates resolves the reference to the contracts behind it.
    ///
    /// # Examples
    ///
    /// Resolving an application's library requirements against a
    /// universe of known contracts:
    ///
    /// ```rust
    /// use contrato::{Contract, Universe};
    /// use serde_json::json;
    ///
    /// let mut universe = Universe::new();
    /// for candidate in [
    ///     json!({ "type": "sw.library", "slug": "glibc", "version": "2.31" }),
    ///     json!({ "type": "sw.library", "slug": "glibc", "version": "2.10" }),
    ///     json!({ "type": "sw.library", "slug": "openssl", "version": "3.0.0" }),
    /// ] {
    ///     universe.add_child(Contract::try_from(candidate)?).unwrap();
    /// }
    ///
    /// let app = Contract::try_from(json!({
    ///     "type": "sw.application",
    ///     "slug": "myapp",
    ///     "requires": [{ "type": "sw.library", "slug": "glibc", "version": ">=2.17" }]
    /// }))?;
    ///
    /// let resolved: Vec<String> = app
    ///     .requirement_matchers_for_type("sw.library")
    ///     .flat_map(|matcher| universe.find_children(matcher))
    ///     .map(Contract::get_reference_string)
    ///     .collect();
    ///
    /// assert_eq!(resolved, ["glibc@2.31"]);
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn requirement_matchers_for_type(&self, kind: &str) -> impl Iterator<Item = &Matcher> {
        self.requirements.matchers.get(kind).into_iter().flatten()
    }

    /// Returns a reference to the underlying [`RawContract`].
    pub(crate) fn raw(&self) -> &RawContract {
        &self.raw
    }
}

/// Static helpers.
impl Contract {
    /// Expands a source contract into one concrete contract per variant,
    /// plus one per alias.
    ///
    /// Each variant is merged onto the base contract. Every alias then
    /// yields its own contract, whose `slug` is the alias and whose
    /// `canonical_slug` is the original slug; the alias contracts come
    /// before the contract they are aliases of.
    ///
    /// # Errors
    ///
    /// Returns the first [`Error`] raised while constructing one of the
    /// expanded contracts — for instance when a variant completes a
    /// templated `slug` with an invalid value.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use contrato::{Contract, RawContract};
    /// use serde_json::json;
    ///
    /// let raw = RawContract::try_from(json!({
    ///     "type": "hw.device-type",
    ///     "slug": "raspberrypi4-64",
    ///     "aliases": ["rpi4"],
    ///     "variants": [{ "version": "1" }, { "version": "2" }]
    /// }))?;
    ///
    /// let expanded = Contract::build(raw).unwrap();
    /// let refs: Vec<_> = expanded.iter().map(|c| c.get_reference_string()).collect();
    /// assert_eq!(refs, ["rpi4@1", "raspberrypi4-64@1", "rpi4@2", "raspberrypi4-64@2"]);
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn build(source: RawContract) -> Result<Vec<Contract>, Error> {
        let mut result = Vec::new();
        for mut base in variants::build(source) {
            let aliases: Vec<Slug> = std::mem::take(&mut base.body.aliases);

            for alias in aliases {
                let mut alias_contract = base.clone();
                alias_contract.canonical_slug = base.body.slug.clone();
                alias_contract.body.slug = Some(alias);
                result.push(Contract::new(alias_contract)?);
            }
            result.push(Contract::new(base)?);
        }
        Ok(result)
    }
}

/// Children management.
impl Contract {
    /// Adds a child contract to this contract.
    ///
    /// Adding a child equal to one already present is a no-op.
    ///
    /// # Errors
    ///
    /// Returns [`Error::OverlappingChildTypes`] when the new child cannot
    /// be nested alongside the existing ones, [`Error::MissingChildSlug`]
    /// when the child has no slug to be keyed by, and
    /// [`Error::InvalidChildType`] when the child type is not a valid
    /// path. Nothing is inserted in any of those cases.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use contrato::Contract;
    /// use serde_json::json;
    ///
    /// let mut os = Contract::try_from(json!({ "type": "sw.os", "slug": "balenaos" }))?;
    /// let service = Contract::try_from(json!({
    ///     "type": "sw.service", "slug": "balena-engine"
    /// }))?;
    ///
    /// os.add_child(service).unwrap();
    /// assert_eq!(os.get_children().len(), 1);
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn add_child(&mut self, contract: Contract) -> Result<&mut Self, Error> {
        self.add_children([contract])
    }

    /// Removes a child contract from this contract.
    ///
    /// The child is identified by equality, so any contract holding the
    /// same data as a stored child removes it. Removing a child that is
    /// not present is a no-op.
    pub fn remove_child(&mut self, contract: &Contract) -> &mut Self {
        if self.children.remove_by_hash(contract.hash()) {
            self.rebuild();
        }
        self
    }

    /// Adds multiple child contracts to this contract, cheaper than
    /// repeated [`Self::add_child`] calls.
    ///
    /// Duplicates, whether already stored or repeated within the batch,
    /// are ignored.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::add_child`]. The batch is
    /// validated before the first insertion, so the call is
    /// all-or-nothing.
    pub fn add_children(
        &mut self,
        contracts: impl IntoIterator<Item = Contract>,
    ) -> Result<&mut Self, Error> {
        // One `rebuild` for the whole batch, rather than the O(n²) cost
        // of rebuilding after each insertion. `insert_all` reports
        // `false` when every contract was a duplicate, leaving the
        // derived state (and the hash cache) untouched.
        if self.children.insert_all(contracts.into_iter().collect())? {
            self.rebuild();
        }
        Ok(self)
    }

    /// Appends a requirement to this contract's `requires` list.
    ///
    /// Adding a requirement equal to one already present is a no-op.
    /// `{{this.*}}` placeholders in the requirement are not resolved;
    /// call [`Self::interpolate`] afterwards to resolve them.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use contrato::{Contract, Requirement};
    /// use serde_json::json;
    ///
    /// let mut app = Contract::try_from(json!({ "type": "sw.application", "slug": "my-app" }))?;
    /// let glibc: Requirement = serde_json::from_value(json!({
    ///     "type": "sw.library", "slug": "glibc", "version": ">=2.17"
    /// }))?;
    ///
    /// app.add_requirement(glibc);
    /// assert_eq!(app.requirement_types().collect::<Vec<_>>(), ["sw.library"]);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn add_requirement(&mut self, requirement: Requirement) -> &mut Self {
        if !self.raw.body.requires.contains(&requirement) {
            self.raw.body.requires.push(requirement);
            self.rebuild_requirements();
        }
        self
    }

    /// Looks up a direct child contract by its [`hash`](Self::hash).
    ///
    /// Only direct children of `self` are considered, not children of
    /// children.
    pub fn get_child_by_hash(&self, child_hash: &str) -> Option<&Contract> {
        self.children.get(child_hash)
    }

    /// Returns every descendant of this contract: its direct children,
    /// their children, and so on.
    ///
    /// Use [`Self::get_children_filtered`] to constrain the result to a
    /// set of types.
    ///
    /// ```rust
    /// use contrato::Contract;
    /// use serde_json::json;
    ///
    /// let os = Contract::try_from(json!({
    ///     "type": "sw.os",
    ///     "slug": "balenaos",
    ///     "children": [{
    ///         "type": "sw.service",
    ///         "slug": "balena-engine",
    ///         "children": [{ "type": "sw.feature", "slug": "overlay2" }]
    ///     }]
    /// }))?;
    ///
    /// assert_eq!(os.get_children().len(), 2);
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn get_children(&self) -> Vec<&Contract> {
        let mut out = Vec::new();
        self.collect_children(&[], &mut out);
        out
    }

    /// Returns every descendant whose type is in `types`.
    ///
    /// Non-matching descendants are still traversed, so a match nested
    /// under a non-matching parent is still returned. Duplicate entries
    /// in `types` are harmless.
    pub fn get_children_filtered(&self, types: &[&str]) -> Vec<&Contract> {
        // A slice rather than a set: call sites pass one or a handful of
        // types, where a linear scan beats hashing and costs the caller
        // no allocation.
        let mut out = Vec::new();
        self.collect_children(types, &mut out);
        out
    }

    /// Shared recursion for [`Self::get_children`] and
    /// [`Self::get_children_filtered`].
    ///
    /// An empty `types` slice means "no filter" and every visited
    /// child is pushed. Otherwise, only children whose type appears in
    /// the slice are pushed, but recursion always continues into every
    /// child so that matching descendants under a non-matching parent
    /// are still surfaced.
    fn collect_children<'a>(&'a self, types: &[&str], out: &mut Vec<&'a Contract>) {
        for child in self.children.values() {
            if types.is_empty() || types.contains(&child.get_type()) {
                out.push(child);
            }
            child.collect_children(types, out);
        }
    }

    /// Returns every descendant whose type is `type_`.
    ///
    /// Shorthand for [`Self::get_children_filtered`] with a single type.
    /// To narrow by slug, version or `data`, use [`Self::find_children`].
    pub fn get_children_by_type(&self, type_: &str) -> Vec<&Contract> {
        self.get_children_filtered(&[type_])
    }

    /// Returns the deduplicated types of every descendant of this
    /// contract. The order is unspecified.
    pub fn get_children_types(&self) -> Vec<String> {
        let mut acc = HashSet::new();
        self.collect_children_types_into(&mut acc);
        acc.into_iter().collect()
    }

    /// Recursive helper for [`Self::get_children_types`] that extends
    /// the given accumulator with this contract's direct child types
    /// and every descendant's types. Avoids the per-node allocations
    /// of the naive "return a fresh `HashSet` and `extend`" pattern.
    fn collect_children_types_into(&self, acc: &mut HashSet<String>) {
        for ty in self.children.types() {
            acc.insert(ty.to_string());
        }
        for child in self.children.values() {
            child.collect_children_types_into(acc);
        }
    }
}

/// Matcher-based child search.
impl Contract {
    /// Returns every descendant matching `matcher`.
    ///
    /// A descendant matches when its type equals the matcher's, and —
    /// where the matcher sets them — its slug is equal, its version
    /// satisfies the requirement, and its `data` contains everything in
    /// the matcher's `data` (nested objects are compared the same way;
    /// extra keys are ignored).
    ///
    /// ```rust
    /// use contrato::{Contract, Matcher};
    /// use serde_json::json;
    ///
    /// let os = Contract::try_from(json!({
    ///     "type": "sw.os",
    ///     "slug": "balenaos",
    ///     "children": [
    ///         { "type": "sw.service", "slug": "balena-engine", "version": "20.10.43" },
    ///         { "type": "sw.service", "slug": "NetworkManager", "version": "0.6.0" }
    ///     ]
    /// }))?;
    ///
    /// let matcher = Matcher::new("sw.service").with_version(">=20");
    /// let found = os.find_children(&matcher);
    ///
    /// assert_eq!(found.len(), 1);
    /// assert_eq!(found[0].get_slug(), Some("balena-engine"));
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn find_children(&self, matcher: &Matcher) -> Vec<&Contract> {
        let target_type = matcher.kind.as_str();
        if !Self::has_descendant_type_in(&self.children, target_type) {
            return Vec::new();
        }

        let target_slug = matcher.slug.as_ref().map(Slug::as_str);
        let mut out = Vec::new();
        Self::collect_find_children_walk(
            &self.children,
            target_type,
            target_slug,
            matcher.version.as_ref(),
            matcher.data.as_ref(),
            &mut out,
        );
        out
    }

    /// Returns `true` when `ty` appears anywhere in the closure of
    /// child types reachable from `children`. Short-circuits on the
    /// first positive match.
    fn has_descendant_type_in(children: &ContractIndex, ty: &str) -> bool {
        if children.has_type(ty) {
            return true;
        }
        for child in children.values() {
            if Self::has_descendant_type_in(&child.children, ty) {
                return true;
            }
        }
        false
    }

    /// Visits the passed-in [`ContractIndex`] as a candidate parent
    /// (inspecting its direct children via the type / type+slug
    /// indexes), then recurses into each direct child's own
    /// children index so descendants also contribute candidates.
    fn collect_find_children_walk<'a>(
        children: &'a ContractIndex,
        target_type: &str,
        target_slug: Option<&str>,
        required_version: Option<&VersionReq>,
        pattern: Option<&Value>,
        out: &mut Vec<&'a Contract>,
    ) {
        if children.has_type(target_type) {
            match target_slug {
                Some(slug) => {
                    for child_hash in children.hashes_by_type_slug(target_type, slug) {
                        if let Some(c) = Self::candidate_if_match(
                            children,
                            child_hash,
                            required_version,
                            pattern,
                        ) {
                            out.push(c);
                        }
                    }
                }
                None => {
                    for child_hash in children.hashes_by_type(target_type) {
                        if let Some(c) = Self::candidate_if_match(
                            children,
                            child_hash,
                            required_version,
                            pattern,
                        ) {
                            out.push(c);
                        }
                    }
                }
            }
        }
        for child in children.values() {
            Self::collect_find_children_walk(
                &child.children,
                target_type,
                target_slug,
                required_version,
                pattern,
                out,
            );
        }
    }

    /// Returns the child at `child_hash` when it passes the `data`
    /// partial-match and version filters, or `None` otherwise.
    ///
    /// **Partial-match scope**: the matcher's `data` payload is
    /// matched against the child's own `data` field only. A child
    /// with no `data` field cannot satisfy a non-trivial pattern
    /// and is rejected.
    fn candidate_if_match<'a>(
        children: &'a ContractIndex,
        child_hash: &str,
        required_version: Option<&VersionReq>,
        pattern: Option<&Value>,
    ) -> Option<&'a Contract> {
        let child = children.get(child_hash)?;

        if let Some(pat) = pattern {
            let child_data = child.raw.body.data.as_ref()?;
            if !partial_match(pat, child_data) {
                return None;
            }
        }

        if !version_match(child.raw.body.version.as_ref(), required_version) {
            return None;
        }

        Some(child)
    }

    /// Boolean short-circuit variant of [`Self::find_children`].
    ///
    /// Returns `true` as soon as any child across the full descendant
    /// walk satisfies the matcher — no `Vec<&Contract>` is ever
    /// materialized on the hot validation path.
    fn any_child_matches_in(children: &ContractIndex, matcher: &Matcher) -> bool {
        let target_type = matcher.kind.as_str();
        if !Self::has_descendant_type_in(children, target_type) {
            return false;
        }

        let target_slug = matcher.slug.as_ref().map(Slug::as_str);
        Self::any_child_matches_walk(
            children,
            target_type,
            target_slug,
            matcher.version.as_ref(),
            matcher.data.as_ref(),
        )
    }

    /// Recursive short-circuit counterpart to
    /// [`Self::collect_find_children_walk`].
    fn any_child_matches_walk(
        children: &ContractIndex,
        target_type: &str,
        target_slug: Option<&str>,
        required_version: Option<&VersionReq>,
        pattern: Option<&Value>,
    ) -> bool {
        if children.has_type(target_type) {
            match target_slug {
                Some(slug) => {
                    for child_hash in children.hashes_by_type_slug(target_type, slug) {
                        if Self::candidate_if_match(children, child_hash, required_version, pattern)
                            .is_some()
                        {
                            return true;
                        }
                    }
                }
                None => {
                    for child_hash in children.hashes_by_type(target_type) {
                        if Self::candidate_if_match(children, child_hash, required_version, pattern)
                            .is_some()
                        {
                            return true;
                        }
                    }
                }
            }
        }
        for child in children.values() {
            if Self::any_child_matches_walk(
                &child.children,
                target_type,
                target_slug,
                required_version,
                pattern,
            ) {
                return true;
            }
        }
        false
    }
}

/// Requirement satisfaction.
impl Contract {
    /// Returns `true` when everything `contract` requires is provided by
    /// the descendants of `self`.
    ///
    /// The requirements checked are `contract`'s own plus those of every
    /// descendant of **`contract`**. A contract that requires nothing is
    /// always satisfied.
    ///
    /// `types`, when supplied, restricts the check to requirements
    /// targeting those types; requirements on any other type are treated
    /// as satisfied. Pass `None` to check every requirement.
    ///
    /// ```rust
    /// use contrato::Contract;
    /// use serde_json::json;
    ///
    /// let os = Contract::try_from(json!({
    ///     "type": "sw.os",
    ///     "slug": "balenaos",
    ///     "children": [{ "type": "sw.library", "slug": "glibc", "version": "2.31" }]
    /// }))?;
    ///
    /// let app = Contract::try_from(json!({
    ///     "type": "sw.application",
    ///     "slug": "myapp",
    ///     "requires": [{ "type": "sw.library", "slug": "glibc", "version": ">=2.17" }]
    /// }))?;
    ///
    /// assert!(os.satisfies_child_contract(&app, None));
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn satisfies_child_contract(&self, contract: &Contract, types: Option<&[&str]>) -> bool {
        Self::check_contract_satisfied_recursive(&self.children, contract, types)
    }

    /// Recursive worker for [`Self::satisfies_child_contract`].
    ///
    /// Walks `contract`'s own compiled requirements, then recurses
    /// into every direct child so each descendant's compiled
    /// requirements are checked under the same satisfaction scope.
    /// Short-circuits on the first unsatisfied conjunct.
    fn check_contract_satisfied_recursive(
        children: &ContractIndex,
        contract: &Contract,
        types: Option<&[&str]>,
    ) -> bool {
        for req in contract.requirements.compiled.iter() {
            if !Self::is_requirement_satisfied_in(children, req, types) {
                return false;
            }
        }
        for child in contract.children.values() {
            if !Self::check_contract_satisfied_recursive(children, child, types) {
                return false;
            }
        }
        true
    }

    /// Returns the requirements of `contract` that the descendants of
    /// `self` do not provide — the detail behind a `false` from
    /// [`Self::satisfies_child_contract`], which it matches in scope and
    /// in the meaning of `types`.
    ///
    /// ```rust
    /// use contrato::Contract;
    /// use serde_json::json;
    ///
    /// let os = Contract::try_from(json!({
    ///     "type": "sw.os",
    ///     "slug": "balenaos",
    ///     "children": [{ "type": "sw.library", "slug": "glibc", "version": "2.10" }]
    /// }))?;
    ///
    /// let app = Contract::try_from(json!({
    ///     "type": "sw.application",
    ///     "slug": "myapp",
    ///     "requires": [{ "type": "sw.library", "slug": "glibc", "version": ">=2.17" }]
    /// }))?;
    ///
    /// let missing = os.get_not_satisfied_child_requirements(&app, None);
    /// assert_eq!(missing.len(), 1);
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn get_not_satisfied_child_requirements(
        &self,
        contract: &Contract,
        types: Option<&[&str]>,
    ) -> Vec<Requirement> {
        let mut out = Vec::new();
        Self::collect_not_satisfied_recursive(&self.children, contract, types, &mut out);
        out
    }

    /// Recursive worker for
    /// [`Self::get_not_satisfied_child_requirements`].
    ///
    /// Walks `contract`'s compiled requirements together with every
    /// descendant's, cloning the unsatisfied subset into `out`.
    /// Does **not** short-circuit — all conjuncts are evaluated so
    /// the full unsatisfied list can be reported.
    fn collect_not_satisfied_recursive(
        children: &ContractIndex,
        contract: &Contract,
        types: Option<&[&str]>,
        out: &mut Vec<Requirement>,
    ) {
        for req in contract.requirements.compiled.iter() {
            if !Self::is_requirement_satisfied_in(children, req, types) {
                out.push(req.clone());
            }
        }
        for child in contract.children.values() {
            Self::collect_not_satisfied_recursive(children, child, types, out);
        }
    }

    /// Returns `true` when every descendant of `self` has its
    /// requirements provided by the other descendants of `self` —
    /// i.e. this contract is internally consistent.
    ///
    /// `types`, when supplied, skips descendants that require nothing of
    /// those types; their own descendants are still checked. A contract
    /// with no descendants is satisfied.
    ///
    /// ```rust
    /// use contrato::Contract;
    /// use serde_json::json;
    ///
    /// let os = Contract::try_from(json!({
    ///     "type": "sw.os",
    ///     "slug": "balenaos",
    ///     "children": [
    ///         { "type": "sw.library", "slug": "glibc", "version": "2.31" },
    ///         {
    ///             "type": "sw.utility",
    ///             "slug": "curl",
    ///             "requires": [{ "type": "sw.library", "slug": "glibc", "version": ">=2.17" }]
    ///         }
    ///     ]
    /// }))?;
    ///
    /// assert!(os.are_children_satisfied(None));
    /// # Ok::<(), contrato::Error>(())
    /// ```
    pub fn are_children_satisfied(&self, types: Option<&[&str]>) -> bool {
        let root_children = &self.children;
        Self::check_descendants_satisfied_recursive(root_children, root_children, types)
    }

    /// Recursive worker for [`Self::are_children_satisfied`].
    ///
    /// The `root_children` argument stays fixed across the whole
    /// recursion — it identifies the contract whose children and
    /// capabilities are the full satisfaction scope for every
    /// descendant's requirements. Critically, this is **not** only
    /// the top-level direct children: the search helpers
    /// ([`Self::any_child_matches_in`]) recurse through
    /// `root_children.values()`'s own sub-indexes, so a requirement
    /// in one subtree can be satisfied by a contract in any other
    /// subtree. Keeping `root_children` fixed while advancing
    /// `walk` preserves that cross-subtree visibility.
    ///
    /// The `walk` argument advances to each nested [`ContractIndex`]
    /// as we descend, so every descendant is visited exactly once.
    /// A disjoint descendant's own requirements are skipped but
    /// recursion still enters its subtree so its own descendants
    /// still contribute their requirements to the overall check.
    fn check_descendants_satisfied_recursive(
        root_children: &ContractIndex,
        walk: &ContractIndex,
        types: Option<&[&str]>,
    ) -> bool {
        for descendant in walk.values() {
            let evaluate_own = !matches!(
                types,
                Some(allowed) if Self::types_disjoint(allowed, &descendant.requirements)
            );
            if evaluate_own {
                for req in descendant.requirements.compiled.iter() {
                    if !Self::is_requirement_satisfied_in(root_children, req, types) {
                        return false;
                    }
                }
            }
            if !Self::check_descendants_satisfied_recursive(
                root_children,
                &descendant.children,
                types,
            ) {
                return false;
            }
        }
        true
    }

    /// Returns the requirements that the descendants of `self` leave
    /// unsatisfied — the detail behind a `false` from
    /// [`Self::are_children_satisfied`].
    ///
    /// The `types` filter behaves differently here than on
    /// [`Self::are_children_satisfied`]: a descendant that requires
    /// nothing of those types is not skipped, all of its requirements
    /// are reported unsatisfied. They target types the caller excluded
    /// from the check, so nothing in scope can satisfy them.
    pub fn get_all_not_satisfied_child_requirements(
        &self,
        types: Option<&[&str]>,
    ) -> Vec<Requirement> {
        let root_children = &self.children;
        let mut out = Vec::new();
        Self::collect_all_not_satisfied_recursive(root_children, root_children, types, &mut out);
        out
    }

    /// Recursive worker for
    /// [`Self::get_all_not_satisfied_child_requirements`].
    ///
    /// Picks per-descendant between two branches based on the
    /// disjoint-filter check — disjoint descendants contribute their
    /// own compiled requirements wholesale (no per-conjunct check),
    /// non-disjoint descendants contribute only the unsatisfied
    /// subset. In both cases the walk then recurses into the
    /// descendant's children.
    fn collect_all_not_satisfied_recursive(
        root_children: &ContractIndex,
        walk: &ContractIndex,
        types: Option<&[&str]>,
        out: &mut Vec<Requirement>,
    ) {
        for descendant in walk.values() {
            let disjoint = matches!(
                types,
                Some(allowed) if Self::types_disjoint(allowed, &descendant.requirements)
            );
            if disjoint {
                out.extend(descendant.requirements.compiled.iter().cloned());
            } else {
                for req in descendant.requirements.compiled.iter() {
                    if !Self::is_requirement_satisfied_in(root_children, req, types) {
                        out.push(req.clone());
                    }
                }
            }
            Self::collect_all_not_satisfied_recursive(
                root_children,
                &descendant.children,
                types,
                out,
            );
        }
    }

    /// Returns `true` when `allowed` and `child_types` share no
    /// element.
    fn types_disjoint(allowed: &[&str], requirements: &RequirementsIndex) -> bool {
        !allowed
            .iter()
            .any(|t| requirements.matchers.contains_key(*t))
    }

    /// Evaluates a single compiled requirement against the root
    /// described by `children`.
    ///
    /// Dispatches on the [`Requirement`] variant:
    ///
    /// - [`Match`](Requirement::Match): satisfied when
    ///   [`Self::any_child_matches_in`] reports a match, or when the
    ///   requirement's type is not in `types` (the caller has opted out
    ///   of evaluating this type).
    /// - [`Or`](Requirement::Or): satisfied when at least one inner
    ///   matcher whose type is allowed by `types` has a match, or when
    ///   no inner matcher is of an allowed type (empty disjunction
    ///   after filtering is trivially satisfied).
    /// - [`Not`](Requirement::Not): satisfied when no inner matcher
    ///   whose type is allowed by `types` has a match. An empty `Not`
    ///   is trivially satisfied.
    fn is_requirement_satisfied_in(
        children: &ContractIndex,
        req: &Requirement,
        types: Option<&[&str]>,
    ) -> bool {
        let should_evaluate = |kind: &str| -> bool {
            match types {
                Some(slice) => slice.contains(&kind),
                None => true,
            }
        };

        match req {
            Requirement::Match(m) => {
                if !should_evaluate(m.kind.as_str()) {
                    return true;
                }
                Self::any_child_matches_in(children, m)
            }
            Requirement::Or(items) => {
                let mut any_applicable = false;
                for m in items {
                    if !should_evaluate(m.kind.as_str()) {
                        continue;
                    }
                    any_applicable = true;
                    if Self::any_child_matches_in(children, m) {
                        return true;
                    }
                }
                !any_applicable
            }
            Requirement::Not(items) => {
                for m in items {
                    if !should_evaluate(m.kind.as_str()) {
                        continue;
                    }
                    if Self::any_child_matches_in(children, m) {
                        return false;
                    }
                }
                true
            }
        }
    }
}

impl TryFrom<Value> for Contract {
    type Error = Error;

    /// Builds a contract from a JSON [`Value`], nesting its children and
    /// interpolating its `{{this.*}}` expressions.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Deserialization`] when the value is not a
    /// contract document, and the errors of construction —
    /// [`Error::InvalidIdentifier`], [`Error::OverlappingChildTypes`],
    /// [`Error::MissingChildSlug`] or [`Error::InvalidChildType`] —
    /// when the document is well formed but the contract it describes
    /// is not.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use contrato::Contract;
    /// use serde_json::json;
    ///
    /// let os = Contract::try_from(json!({
    ///     "type": "sw.os",
    ///     "slug": "balenaos",
    ///     "version": "6.1.2"
    /// }))?;
    ///
    /// assert_eq!(os.get_reference_string(), "balenaos@6.1.2");
    /// # Ok::<(), contrato::Error>(())
    /// ```
    fn try_from(value: Value) -> Result<Self, Self::Error> {
        Self::new(RawContract::try_from(value)?)
    }
}

impl Serialize for Contract {
    /// Serializes a contract by serializing its underlying raw data.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.raw.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Contract {
    /// Deserializes a contract, nesting its children and interpolating
    /// its `{{this.*}}` expressions.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawContract::deserialize(deserializer)?;
        Contract::new(raw).map_err(de::Error::custom)
    }
}

impl PartialEq for Contract {
    /// Two contracts are equal when they hold the same data, regardless
    /// of the order its properties were written in.
    fn eq(&self, other: &Self) -> bool {
        self.hash() == other.hash()
    }
}

impl Eq for Contract {}

impl std::hash::Hash for Contract {
    /// Hashes the contract through its deterministic
    /// [`hash`](Contract::hash), so equal contracts hash alike.
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.hash().hash(state);
    }
}

impl fmt::Debug for Contract {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Contract")
            .field("raw", &self.raw)
            .field("hash", &self.hash)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Deserializes a JSON literal into a [`RawContract`] for testing.
    fn raw(value: Value) -> RawContract {
        serde_json::from_value(value).expect("valid raw contract")
    }

    /// Constructs a [`Contract`] directly from a JSON literal.
    fn contract(value: Value) -> Contract {
        Contract::new(raw(value)).expect("valid contract")
    }

    // ── Construction ─────────────────────────────────────────────────────

    #[test]
    fn constructor_simple_contract() {
        let c = contract(json!({
            "type": "arch.sw",
            "name": "armv7hf",
            "slug": "armv7hf"
        }));

        assert_eq!(c.get_type(), "arch.sw");
        assert_eq!(c.get_slug(), Some("armv7hf"));
        assert_eq!(c.hash().len(), 64, "SHA-256 hex digest is 64 characters");
        assert_eq!(c.children.types().count(), 0);
        assert!(c.requirements.matchers.is_empty());
        assert!(c.requirements.compiled.is_empty());
    }

    #[test]
    fn try_from_value_builds_the_contract() {
        let c = Contract::try_from(json!({
            "type": "sw.os",
            "slug": "balenaos",
            "version": "6.1.2",
            "children": [{ "type": "sw.service", "slug": "balena-engine" }]
        }))
        .expect("valid contract");

        assert_eq!(c.get_reference_string(), "balenaos@6.1.2");
        assert_eq!(c.get_children().len(), 1);
    }

    #[test]
    fn try_from_value_reports_deserialization_failures() {
        let err = Contract::try_from(json!({ "slug": "balenaos" }))
            .expect_err("a contract without a type cannot be deserialized");

        assert!(matches!(err, Error::Deserialization { .. }), "{err:?}");
        assert!(err.to_string().contains("type"), "{err}");
    }

    #[test]
    fn try_from_value_reports_construction_failures() {
        let err = Contract::try_from(json!({
            "type": "sw.os",
            "slug": "balenaos",
            "children": [
                { "type": "sw.os", "slug": "debian" },
                { "type": "sw.os.kernel", "slug": "linux" }
            ]
        }))
        .expect_err("overlapping child types cannot be nested");

        assert!(
            matches!(err, Error::OverlappingChildTypes { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn constructor_via_deserialize() {
        let c: Contract = serde_json::from_value(json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy",
            "name": "Debian Wheezy"
        }))
        .expect("deserialize contract");
        assert_eq!(c.get_type(), "sw.os");
        assert_eq!(c.get_slug(), Some("debian"));
        assert_eq!(c.hash().len(), 64);
    }

    #[test]
    fn hash_is_lazy_and_recomputes_after_rebuild() {
        // A fresh contract has an empty OnceLock; the first hash() call
        // populates it. After a mutation that invalidates the cell, the
        // next hash() call must recompute.
        let mut c = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy"
        }));
        let initial = c.hash().to_string();
        // Call again — must return the cached value.
        assert_eq!(c.hash(), initial);

        c.add_child(contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf"
        })))
        .unwrap();
        // add_child -> rebuild -> invalidate_hash; the next hash() call
        // should produce a different digest.
        assert_ne!(c.hash(), initial);
    }

    #[test]
    fn hash_clone_mutation_does_not_affect_original() {
        // `OnceLock::clone` copies the current state of the cell, so a
        // clone of an already-hashed contract starts life with a
        // populated cell. The invariant we need to pin is that a
        // subsequent mutation on the clone does *not* leak back into
        // the original: `rebuild` on the clone must replace the
        // clone's cell without touching the original's, and both
        // contracts must end up with hashes consistent with their own
        // `raw` data.
        let original = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy"
        }));
        let original_hash = original.hash().to_string();

        let mut clone = original.clone();
        // Clone carries the already-computed hash forward.
        assert_eq!(clone.hash(), original_hash);

        clone
            .add_child(contract(json!({
                "type": "arch.sw",
                "slug": "armv7hf"
            })))
            .unwrap();

        // Original is untouched.
        assert_eq!(original.hash(), original_hash);
        // Clone recomputed to a new digest.
        assert_ne!(clone.hash(), original_hash);
    }

    // ── Accessors ─────────────────────────────────────────────────────────

    #[test]
    fn get_type_returns_type() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        assert_eq!(c.get_type(), "arch.sw");
    }

    #[test]
    fn get_slug_returns_slug() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        assert_eq!(c.get_slug(), Some("armv7hf"));
    }

    #[test]
    fn get_version_returns_version() {
        let c = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy",
            "name": "Debian Wheezy"
        }));
        assert_eq!(c.get_version().as_deref(), Some("wheezy"));
    }

    #[test]
    fn get_version_returns_none_when_absent() {
        let c = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "name": "Debian"
        }));
        assert_eq!(c.get_version(), None);
    }

    #[test]
    fn get_canonical_slug_falls_back_to_slug() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        assert_eq!(c.get_canonical_slug(), Some("armv7hf"));
    }

    #[test]
    fn get_canonical_slug_returns_canonical_slug_when_present() {
        let c = contract(json!({
            "type": "hw.device-type",
            "slug": "rpi",
            "canonicalSlug": "raspberrypi"
        }));
        assert_eq!(c.get_canonical_slug(), Some("raspberrypi"));
    }

    #[test]
    fn get_reference_string_without_version() {
        let c = contract(json!({
            "type": "sw.arch",
            "slug": "armv7hf",
            "name": "ARMV7HF"
        }));
        assert_eq!(c.get_reference_string(), "armv7hf");
    }

    #[test]
    fn get_reference_string_with_version() {
        let c = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy",
            "name": "Debian Wheezy"
        }));
        assert_eq!(c.get_reference_string(), "debian@wheezy");
    }

    #[test]
    fn get_all_slugs_without_aliases() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        let slugs: HashSet<&str> = c.get_all_slugs().collect();
        assert_eq!(slugs.len(), 1);
        assert!(slugs.contains("armv7hf"));
    }

    #[test]
    fn get_all_slugs_with_aliases() {
        let c = contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi",
            "name": "Raspberry Pi",
            "aliases": ["rpi", "raspberry-pi"]
        }));
        let slugs: HashSet<&str> = c.get_all_slugs().collect();
        assert_eq!(slugs.len(), 3);
        assert!(slugs.contains("raspberrypi"));
        assert!(slugs.contains("rpi"));
        assert!(slugs.contains("raspberry-pi"));
    }

    #[test]
    fn get_all_slugs_with_empty_aliases() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf",
            "aliases": []
        }));
        let slugs: HashSet<&str> = c.get_all_slugs().collect();
        assert_eq!(slugs.len(), 1);
        assert!(slugs.contains("armv7hf"));
    }

    #[test]
    fn has_aliases_false_when_absent() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        assert!(!c.has_aliases());
    }

    #[test]
    fn has_aliases_true_when_present() {
        let c = contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi",
            "name": "Raspberry Pi",
            "aliases": ["rpi", "raspberry-pi"]
        }));
        assert!(c.has_aliases());
    }

    #[test]
    fn has_aliases_false_when_empty_array() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf",
            "aliases": []
        }));
        assert!(!c.has_aliases());
    }

    // ── Hash ──────────────────────────────────────────────────────────────

    #[test]
    fn hash_equal_contracts_have_equal_hashes() {
        let a = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        let b = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        assert_eq!(a.hash(), b.hash());
    }

    #[test]
    fn hash_different_contracts_have_different_hashes() {
        let a = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        let b = contract(json!({
            "type": "arch.sw",
            "slug": "i386",
            "name": "i386"
        }));
        assert_ne!(a.hash(), b.hash());
    }

    #[test]
    fn rebuild_after_mutation_yields_new_hash() {
        // Direct raw mutation followed by rebuild must invalidate the
        // cached hash so the next read reflects the change.
        let mut c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        let original = c.hash().to_string();
        c.raw.body.name = Some("ARM v7".to_string());
        c.rebuild();
        assert_ne!(c.hash(), original);
    }

    // ── Templates / Interpolate ──────────────────────────────────────────

    #[test]
    fn interpolate_resolves_templates_on_construction() {
        let c = contract(json!({
            "type": "arch.sw",
            "version": "7",
            "name": "ARM v{{this.version}}",
            "slug": "armv7hf"
        }));
        assert_eq!(c.raw.body.name.as_deref(), Some("ARM v7"));
    }

    #[test]
    fn interpolate_leaves_unresolved_templates_intact() {
        let c = contract(json!({
            "type": "arch.sw",
            "name": "{{this.displayName}}",
            "slug": "armv7hf"
        }));
        assert_eq!(c.raw.body.name.as_deref(), Some("{{this.displayName}}"));
    }

    #[test]
    fn interpolate_resolves_templates_after_mutation() {
        let mut c = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy",
            "name": "Debian {{this.data.codename}}",
            "data": {
                "url": "https://example.org/{{this.type}}/{{this.slug}}/{{this.version}}.tar.gz"
            }
        }));

        assert_eq!(
            c.raw.body.data.as_ref().unwrap()["url"],
            json!("https://example.org/sw.os/debian/wheezy.tar.gz")
        );
        c.raw
            .body
            .data
            .as_mut()
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("codename".to_string(), json!("Wheezy"));
        c.interpolate().unwrap();

        assert_eq!(c.raw.body.name.as_deref(), Some("Debian Wheezy"));
    }

    #[test]
    fn interpolate_does_not_template_children() {
        let c = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy",
            "children": {
                "foo": {
                    "bar": {
                        "slug": "{{this.version}}-child",
                        "type": "foo.bar"
                    }
                }
            }
        }));

        // Children are interpolated against their own fields; the child has
        // no `version`, so the template stays unresolved.
        let tree = c.raw.body.children.expect("children present");
        let extracted = children_tree::into_all(tree);
        assert_eq!(extracted.len(), 1);
        assert_eq!(
            extracted[0].body.slug.as_ref().unwrap().as_str(),
            "{{this.version}}-child"
        );
    }

    #[test]
    fn interpolate_resolves_this_children_references() {
        // `Contract::new` moves the children tree out of `raw` to build its
        // index; this locks in that the move happens *after* template
        // compilation, so the parent can still reference its children.
        let c = contract(json!({
            "type": "sw.os",
            "slug": "board-{{this.children.hw.device-type.slug}}",
            "children": {
                "hw": {
                    "device-type": { "type": "hw.device-type", "slug": "raspberrypi4" }
                }
            }
        }));

        assert_eq!(
            c.raw.body.slug.as_ref().unwrap().as_str(),
            "board-raspberrypi4",
            "parent template must resolve against the incoming children tree"
        );
    }

    #[test]
    fn interpolate_keeps_hash_stable_when_raw_unchanged() {
        let mut c = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "name": "Debian"
        }));
        let original = c.hash().to_string();
        c.interpolate().unwrap();
        assert_eq!(c.hash(), original);
    }

    /// A templated identifier is validated once interpolated, not at
    /// parse time.
    #[test]
    fn interpolated_identifiers_that_are_invalid_are_rejected() {
        for (body, expected_field, offender) in [
            (
                json!({
                    "type": "sw.{{this.data.kind}}",
                    "slug": "debian",
                    "data": { "kind": "os arch" }
                }),
                "type",
                "sw.os arch",
            ),
            (
                json!({
                    "type": "sw.os",
                    "slug": "{{this.data.name}}",
                    "data": { "name": "-debian" }
                }),
                "slug",
                "-debian",
            ),
            (
                json!({
                    "type": "sw.os",
                    "slug": "debian",
                    "aliases": ["{{this.data.alias}}"],
                    "data": { "alias": "deb_ian" }
                }),
                "alias",
                "deb_ian",
            ),
        ] {
            let err = Contract::new(raw(body)).unwrap_err();
            assert!(
                matches!(&err, Error::InvalidIdentifier { field, .. } if *field == expected_field),
                "{err}"
            );
            assert!(err.to_string().contains(offender), "{err}");
        }
    }

    /// A `{{this.children.*}}` template only resolves once the children
    /// are in place, so an invalid result surfaces on `interpolate`. The
    /// contract is left unchanged.
    #[test]
    fn interpolate_after_mutation_rejects_an_invalid_result() {
        let mut c = contract(json!({
            "type": "sw.os",
            "slug": "{{this.children.hw.device-type.name}}"
        }));
        c.add_child(contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi4",
            "name": "Raspberry Pi 4"
        })))
        .unwrap();
        let before = serde_json::to_value(&c).unwrap();

        let err = c.interpolate().unwrap_err();
        assert!(
            matches!(&err, Error::InvalidIdentifier { field: "slug", .. }),
            "{err}"
        );
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            before,
            "a failed interpolation must leave the contract untouched"
        );
    }

    /// A variant can complete a templated field with an invalid value.
    #[test]
    fn build_rejects_a_variant_that_interpolates_to_an_invalid_slug() {
        let err = Contract::build(raw(json!({
            "type": "sw.os",
            "slug": "{{this.data.name}}",
            "variants": [{ "data": { "name": "debian wheezy" } }]
        })))
        .unwrap_err();

        assert!(
            matches!(&err, Error::InvalidIdentifier { field: "slug", .. }),
            "{err}"
        );
    }

    // ── Serialize (replaces the old `to_json` helper) ───────────────────

    #[test]
    fn serialize_round_trip_without_children() {
        let source = json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy",
            "name": "Debian Wheezy"
        });
        let c = contract(source.clone());
        assert_eq!(serde_json::to_value(&c).unwrap(), source);
    }

    #[test]
    fn serialize_round_trip_with_single_child() {
        let source = json!({
            "type": "misc.collection",
            "slug": "my-collection",
            "children": {
                "arch": {
                    "sw": {
                        "type": "arch.sw",
                        "name": "armv7hf",
                        "slug": "armv7hf"
                    }
                }
            }
        });
        let c = contract(source.clone());
        assert_eq!(serde_json::to_value(&c).unwrap(), source);
    }

    #[test]
    fn serialize_round_trip_with_two_children_same_type() {
        let source = json!({
            "type": "misc.collection",
            "slug": "my-collection",
            "children": {
                "arch": {
                    "sw": {
                        "armv7hf": {
                            "type": "arch.sw",
                            "name": "armv7hf",
                            "slug": "armv7hf"
                        },
                        "armel": {
                            "type": "arch.sw",
                            "name": "armel",
                            "slug": "armel"
                        }
                    }
                }
            }
        });
        let c = contract(source.clone());
        assert_eq!(serde_json::to_value(&c).unwrap(), source);
    }

    // ── Equality (PartialEq / Eq) ────────────────────────────────────────

    #[test]
    fn eq_true_for_equal_contracts() {
        let a = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        let b = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        assert_eq!(a, b);
    }

    #[test]
    fn eq_false_for_different_contracts() {
        let a = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        let b = contract(json!({
            "type": "arch.sw",
            "slug": "i386",
            "name": "i386"
        }));
        assert_ne!(a, b);
    }

    // ── Requirements ─────────────────────────────────────────────────────

    #[test]
    fn requirements_empty_when_requires_is_empty() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf",
            "requires": []
        }));
        assert!(c.requirements.matchers.is_empty());
        assert!(c.requirements.compiled.is_empty());
    }

    #[test]
    fn requirements_simple_match() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf",
            "requires": [
                {"type": "hw.device-type", "slug": "raspberry-pi"}
            ]
        }));
        assert_eq!(c.requirements.matchers.len(), 1);
        assert_eq!(c.requirements.matchers["hw.device-type"].len(), 1);
        assert_eq!(c.requirements.compiled.len(), 1);

        // The typed matcher stored in the index is the same `Matcher`
        // that was deserialized from `requires` — no Contract wrapping,
        // no extra fields.
        let matcher = c.requirements.matchers["hw.device-type"]
            .iter()
            .next()
            .unwrap();
        assert_eq!(matcher.kind.as_str(), "hw.device-type");
        assert_eq!(matcher.slug.as_ref().unwrap().as_str(), "raspberry-pi");
        assert!(matcher.version.is_none());
        assert!(matcher.data.is_none());

        // The compiled requirement for a simple `requires` entry is
        // the `Match` variant carrying the same matcher.
        let compiled = c.requirements.compiled.iter().next().unwrap();
        match compiled {
            Requirement::Match(m) => {
                assert_eq!(m.kind.as_str(), "hw.device-type");
                assert_eq!(m.slug.as_ref().unwrap().as_str(), "raspberry-pi");
            }
            other => panic!("expected Match requirement, got {other:?}"),
        }
    }

    #[test]
    fn requirements_duplicate_matchers_deduplicated() {
        let c = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf",
            "requires": [
                {"type": "hw.device-type", "slug": "raspberry-pi"},
                {"type": "hw.device-type", "slug": "raspberry-pi"}
            ]
        }));
        assert_eq!(
            c.requirements.matchers["hw.device-type"].len(),
            1,
            "matchers by type are deduplicated"
        );
        // Compiled requirements deduplicate on equality
        // (Requirement::Match of an identical matcher).
        assert_eq!(c.requirements.compiled.len(), 1);
    }

    #[test]
    fn requirements_or_operation() {
        let c = contract(json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [
                {
                    "or": [
                        {"type": "hw.device-type", "slug": "raspberry-pi"},
                        {"type": "hw.device-type", "slug": "raspberry-pi2"}
                    ]
                }
            ]
        }));
        assert!(c.requirements.matchers.contains_key("hw.device-type"));
        assert_eq!(
            c.requirements.matchers["hw.device-type"].len(),
            2,
            "both disjuncts registered as per-type matchers"
        );
        assert_eq!(
            c.requirements.compiled.len(),
            1,
            "one top-level operation requirement compiled"
        );

        // The compiled requirement preserves the `Or` variant — no
        // conversion to a Contract wrapper with an `operation` tag.
        let compiled = c.requirements.compiled.iter().next().unwrap();
        match compiled {
            Requirement::Or(items) => {
                assert_eq!(items.len(), 2);
                let slugs: HashSet<&str> = items
                    .iter()
                    .map(|m| m.slug.as_ref().unwrap().as_str())
                    .collect();
                assert!(slugs.contains("raspberry-pi"));
                assert!(slugs.contains("raspberry-pi2"));
            }
            other => panic!("expected Or requirement, got {other:?}"),
        }
    }

    #[test]
    fn requirements_not_operation() {
        let c = contract(json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [
                {"not": [{"type": "sw.os", "slug": "windows"}]}
            ]
        }));
        assert!(c.requirements.matchers.contains_key("sw.os"));
        assert_eq!(c.requirements.compiled.len(), 1);

        let compiled = c.requirements.compiled.iter().next().unwrap();
        match compiled {
            Requirement::Not(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].kind.as_str(), "sw.os");
                assert_eq!(items[0].slug.as_ref().unwrap().as_str(), "windows");
            }
            other => panic!("expected Not requirement, got {other:?}"),
        }
    }

    #[test]
    fn requirement_types_reflects_own_requires_entries() {
        let c = contract(json!({
            "type": "sw.stack",
            "slug": "nodejs",
            "requires": [
                {"type": "hw.device-type", "slug": "raspberry-pi"},
                {"type": "arch.sw", "slug": "armv7hf"},
                {"or": [
                    {"type": "sw.os", "slug": "debian"},
                    {"type": "sw.os", "slug": "fedora"}
                ]}
            ]
        }));

        let types: HashSet<&str> = c.requirement_types().collect();
        assert_eq!(types, HashSet::from(["hw.device-type", "arch.sw", "sw.os"]));
    }

    #[test]
    fn requirement_matchers_for_type_returns_registered_matchers() {
        let c = contract(json!({
            "type": "sw.stack",
            "slug": "nodejs",
            "requires": [
                {"type": "hw.device-type", "slug": "raspberry-pi"},
                {"type": "hw.device-type", "slug": "raspberry-pi2"},
                {"type": "arch.sw", "slug": "armv7hf"}
            ]
        }));

        let device_slugs: HashSet<&str> = c
            .requirement_matchers_for_type("hw.device-type")
            .map(|m| m.slug.as_ref().unwrap().as_str())
            .collect();
        assert_eq!(
            device_slugs,
            HashSet::from(["raspberry-pi", "raspberry-pi2"])
        );

        let arch: Vec<&Matcher> = c.requirement_matchers_for_type("arch.sw").collect();
        assert_eq!(arch.len(), 1);
        assert_eq!(arch[0].kind.as_str(), "arch.sw");
        assert_eq!(arch[0].slug.as_ref().unwrap().as_str(), "armv7hf");

        // Unknown requirement type yields an empty iterator.
        assert_eq!(
            c.requirement_matchers_for_type("sw.os").count(),
            0,
            "unknown requirement type returns empty iterator"
        );
    }

    #[test]
    fn add_requirement_updates_requires_index_and_hash() {
        let mut c = stack_with_requires(json!([{"type": "arch.sw", "slug": "armv7hf"}]));

        let req = json!({
            "or": [
                {"type": "sw.os", "slug": "debian"},
                {"type": "sw.os", "slug": "fedora"}
            ]
        });
        c.add_requirement(serde_json::from_value(req.clone()).unwrap());

        // Equality compares hashes of `raw`, so this also covers
        // `raw.requires` and hash invalidation.
        let expected = stack_with_requires(json!([{"type": "arch.sw", "slug": "armv7hf"}, req]));
        assert_eq!(c, expected);
        assert_eq!(c.requirements.compiled.len(), 2);
        assert_eq!(c.requirement_matchers_for_type("sw.os").count(), 2);
    }

    #[test]
    fn add_requirement_duplicate_is_noop() {
        let mut c = stack_with_requires(json!([{"type": "arch.sw", "slug": "armv7hf"}]));
        let original = c.hash().to_string();

        c.add_requirement(
            serde_json::from_value(json!({"type": "arch.sw", "slug": "armv7hf"})).unwrap(),
        );

        assert_eq!(c.requirements.compiled.len(), 1);
        assert_eq!(c.hash(), original);
    }

    #[test]
    fn add_requirement_affects_satisfaction_checks() {
        let os = contract(json!({
            "type": "sw.os",
            "slug": "balenaos",
            "children": [{"type": "arch.sw", "slug": "aarch64"}]
        }));
        let mut app = contract(json!({"type": "sw.application", "slug": "app"}));
        assert!(os.satisfies_child_contract(&app, None));

        app.add_requirement(
            serde_json::from_value(json!({"type": "arch.sw", "slug": "armv7hf"})).unwrap(),
        );
        assert!(!os.satisfies_child_contract(&app, None));
    }

    // ── build ────────────────────────────────────────────────────────────

    #[test]
    fn build_single_contract_no_variants() {
        let contracts = Contract::build(raw(json!({
            "name": "Debian Wheezy",
            "slug": "debian",
            "version": "wheezy",
            "type": "sw.os"
        })))
        .unwrap();
        assert_eq!(contracts.len(), 1);
        assert_eq!(contracts[0].get_slug(), Some("debian"));
        assert_eq!(contracts[0].get_version().as_deref(), Some("wheezy"));
    }

    #[test]
    fn build_expands_templates() {
        let contracts = Contract::build(raw(json!({
            "name": "Debian {{this.data.codename}}",
            "slug": "debian",
            "version": "wheezy",
            "type": "sw.os",
            "data": {
                "codename": "Wheezy",
                "url": "https://example.org/{{this.type}}/{{this.slug}}/{{this.version}}.tar.gz"
            }
        })))
        .unwrap();
        assert_eq!(contracts.len(), 1);
        assert_eq!(contracts[0].raw.body.name.as_deref(), Some("Debian Wheezy"));
        assert_eq!(
            contracts[0].raw.body.data.as_ref().unwrap()["url"],
            json!("https://example.org/sw.os/debian/wheezy.tar.gz")
        );
    }

    #[test]
    fn build_supports_slug_and_type_templates() {
        let contracts = Contract::build(raw(json!({
            "name": "Debian Wheezy",
            "slug": "{{this.data.slug}}",
            "version": "wheezy",
            "type": "{{this.data.type}}",
            "data": {"slug": "debian", "type": "sw.os"}
        })))
        .unwrap();
        assert_eq!(contracts.len(), 1);
        assert_eq!(contracts[0].get_slug(), Some("debian"));
        assert_eq!(contracts[0].get_type(), "sw.os");
    }

    #[test]
    fn build_expands_variants() {
        let contracts = Contract::build(raw(json!({
            "slug": "debian",
            "type": "sw.os",
            "variants": [
                {"version": "wheezy"},
                {"version": "jessie"},
                {"version": "sid"}
            ]
        })))
        .unwrap();
        assert_eq!(contracts.len(), 3);
        let versions: Vec<_> = contracts.iter().map(|c| c.get_version()).collect();
        assert_eq!(
            versions,
            vec![
                Some("wheezy".to_string()),
                Some("jessie".to_string()),
                Some("sid".to_string())
            ]
        );
    }

    #[test]
    fn build_keeps_children_declared_on_base_and_variant() {
        let contracts = Contract::build(raw(json!({
            "slug": "debian",
            "type": "sw.os",
            "children": [
                { "type": "sw.feature", "slug": "secureboot" }
            ],
            "variants": [
                {
                    "version": "wheezy",
                    "children": [
                        { "type": "arch.sw", "slug": "amd64" }
                    ]
                }
            ]
        })))
        .unwrap();
        assert_eq!(contracts.len(), 1);

        let base = matcher("sw.feature", Some("secureboot"), None);
        assert_eq!(contracts[0].find_children(&base).len(), 1);

        let variant = matcher("arch.sw", Some("amd64"), None);
        assert_eq!(contracts[0].find_children(&variant).len(), 1);
    }

    #[test]
    fn build_keeps_same_type_children_declared_on_base_and_variant() {
        // Two capabilities of the same type at the same tree path. Merging the
        // children trees structurally collapses them into one hybrid contract;
        // both must survive the re-index instead.
        let contracts = Contract::build(raw(json!({
            "slug": "myapp",
            "type": "sw.application",
            "children": {
                "sw": { "os": { "type": "sw.os", "slug": "debian" } }
            },
            "variants": [
                {
                    "children": {
                        "sw": { "os": { "type": "sw.os", "slug": "fedora" } }
                    }
                }
            ]
        })))
        .unwrap();
        assert_eq!(contracts.len(), 1);

        let debian = matcher("sw.os", Some("debian"), None);
        assert_eq!(contracts[0].find_children(&debian).len(), 1);

        let fedora = matcher("sw.os", Some("fedora"), None);
        assert_eq!(contracts[0].find_children(&fedora).len(), 1);
    }

    #[test]
    fn build_variants_with_templates() {
        let contracts = Contract::build(raw(json!({
            "name": "debian {{this.version}}",
            "slug": "debian",
            "type": "sw.os",
            "variants": [
                {"version": "wheezy"},
                {"version": "jessie"}
            ]
        })))
        .unwrap();
        assert_eq!(contracts.len(), 2);
        assert_eq!(contracts[0].raw.body.name.as_deref(), Some("debian wheezy"));
        assert_eq!(contracts[1].raw.body.name.as_deref(), Some("debian jessie"));
    }

    #[test]
    fn build_expands_aliases() {
        let contracts = Contract::build(raw(json!({
            "slug": "debian",
            "type": "sw.os",
            "version": "jessie",
            "aliases": ["foo", "bar"]
        })))
        .unwrap();
        assert_eq!(contracts.len(), 3);
        // Aliases come first, base contract last.
        assert_eq!(contracts[0].get_slug(), Some("foo"));
        assert_eq!(contracts[0].get_canonical_slug(), Some("debian"));
        assert_eq!(contracts[1].get_slug(), Some("bar"));
        assert_eq!(contracts[1].get_canonical_slug(), Some("debian"));
        assert_eq!(contracts[2].get_slug(), Some("debian"));
        assert!(!contracts[2].has_aliases());
    }

    #[test]
    fn build_variants_and_aliases() {
        let contracts = Contract::build(raw(json!({
            "name": "debian {{this.version}}",
            "slug": "debian",
            "type": "sw.os",
            "variants": [
                {"version": "wheezy"},
                {"version": "jessie"}
            ],
            "aliases": ["foo", "bar"]
        })))
        .unwrap();
        assert_eq!(contracts.len(), 6);

        let slugs: Vec<_> = contracts
            .iter()
            .map(|c| c.get_slug().unwrap().to_string())
            .collect();
        assert_eq!(slugs, vec!["foo", "bar", "debian", "foo", "bar", "debian"]);

        let versions: Vec<_> = contracts.iter().map(|c| c.get_version().unwrap()).collect();
        assert_eq!(
            versions,
            vec!["wheezy", "wheezy", "wheezy", "jessie", "jessie", "jessie"]
        );
    }

    // ── round-trip ───────────────────────────────────────────────────────

    #[test]
    fn constructor_round_trip_preserves_raw() {
        let source = json!({
            "type": "misc.collection",
            "slug": "my-collection",
            "children": {
                "arch": {
                    "sw": {
                        "type": "arch.sw",
                        "name": "armv7hf",
                        "slug": "armv7hf"
                    }
                }
            }
        });
        let c = contract(source);
        let via_json = serde_json::to_value(&c).unwrap();
        let reconstructed: Contract = serde_json::from_value(via_json).unwrap();
        assert_eq!(c, reconstructed);
    }

    // ── Coverage gaps surfaced by code review ────────────────────────────

    #[test]
    fn requirements_nested_or_inside_or_fails_to_deserialize() {
        // Nested boolean operations are rejected at the type level:
        // `Or` / `Not` carry `Vec<Matcher>`, so an inner `{"or": [...]}`
        // has no `type` field and fails as a matcher.
        let result: Result<RawContract, _> = serde_json::from_value(json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [
                { "or": [
                    { "or": [
                        { "type": "hw.device-type", "slug": "rpi" }
                    ]}
                ]}
            ]
        }));
        assert!(result.is_err());
    }

    #[test]
    fn requirements_nested_not_inside_or_fails_to_deserialize() {
        let result: Result<RawContract, _> = serde_json::from_value(json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [
                { "or": [
                    { "type": "hw.device-type", "slug": "rpi" },
                    { "not": [{ "type": "sw.os", "slug": "windows" }] }
                ]}
            ]
        }));
        assert!(result.is_err());
    }

    #[test]
    // Contract contains a `OnceLock<String>` for lazy hashing, which
    // is interior mutability. Clippy flags types with interior
    // mutability as unsafe `HashSet` keys because a mutation could
    // change the key's hash out from under the set. For `Contract`
    // this is safe: the cell is only ever populated from empty (never
    // overwritten with a different value), and the computed hash is a
    // deterministic SHA-256 of the raw contract data — `Hash` and
    // `PartialEq` both delegate to that cached string, so equal keys
    // always produce equal hashes.
    #[allow(clippy::mutable_key_type)]
    fn hash_impl_is_consistent_with_eq_for_hashed_contracts() {
        use std::collections::HashSet;

        let a = contract(json!({
            "type": "arch.sw",
            "slug": "armv7hf",
            "name": "armv7hf"
        }));
        let a_clone = a.clone();
        let b = contract(json!({
            "type": "arch.sw",
            "slug": "i386",
            "name": "i386"
        }));

        let mut set = HashSet::new();
        set.insert(a);
        // Inserting an equal contract must be deduplicated by the set.
        assert!(!set.insert(a_clone));
        assert!(set.insert(b));
        assert_eq!(set.len(), 2);
    }

    #[test]
    fn get_reference_string_without_slug_or_version() {
        // Deserialization accepts a contract with only a type; get_slug
        // returns None. The reference string degrades to an empty string.
        let c = contract(json!({ "type": "arch.sw" }));
        assert_eq!(c.get_slug(), None);
        assert_eq!(c.get_reference_string(), "");
    }

    #[test]
    fn get_reference_string_without_slug_but_with_version() {
        let c = contract(json!({
            "type": "arch.sw",
            "version": "1.0.0"
        }));
        assert_eq!(c.get_slug(), None);
        // Current behavior: "@1.0.0" — documented degradation for the
        // no-slug case. Pinned here so future changes surface explicitly.
        assert_eq!(c.get_reference_string(), "@1.0.0");
    }

    #[test]
    fn interpolate_preserves_and_templates_extra_fields() {
        // Unknown top-level keys land in `RawContract::extra` via
        // serde(flatten). The interpolate round-trip must preserve them
        // and apply template substitution inside their string values.
        let c = contract(json!({
            "type": "hw.device-type",
            "slug": "rpi",
            "custom_literal": "static-value",
            "custom_templated": "arch={{this.slug}}",
            "nested": { "inner": "t={{this.type}}" }
        }));

        assert_eq!(
            c.raw.extra.get("custom_literal"),
            Some(&json!("static-value"))
        );
        assert_eq!(
            c.raw.extra.get("custom_templated"),
            Some(&json!("arch=rpi"))
        );
        assert_eq!(
            c.raw.extra.get("nested"),
            Some(&json!({ "inner": "t=hw.device-type" }))
        );
    }

    #[test]
    fn rebuild_clears_children_tree_when_index_empties() {
        // Construct a contract with one child, then manually empty the
        // index and rerun rebuild. The raw.children tree must also clear.
        let mut c = contract(json!({
            "type": "misc.collection",
            "slug": "my-collection",
            "children": {
                "arch": {
                    "sw": {
                        "type": "arch.sw",
                        "slug": "armv7hf",
                        "name": "armv7hf"
                    }
                }
            }
        }));
        assert!(c.raw.body.children.is_some());

        c.children = ContractIndex::default();
        c.rebuild();

        assert!(
            c.raw.body.children.is_none(),
            "empty children index must clear raw.body.children"
        );
    }

    // ── children management ──────────────────────────────────────────────

    /// Minimal `sw.os` contract helper (slug + version).
    fn sw_os(slug: &str, version: &str) -> Contract {
        contract(json!({
            "type": "sw.os",
            "slug": slug,
            "version": version,
            "name": format!("{slug} {version}"),
        }))
    }

    /// Minimal `sw.blob` contract helper.
    fn sw_blob(slug: &str, version: &str) -> Contract {
        contract(json!({
            "type": "sw.blob",
            "slug": slug,
            "version": version,
            "name": slug,
        }))
    }

    /// Empty container contract used as the root of tree-shape
    /// children tests.
    fn container() -> Contract {
        contract(json!({ "type": "foo", "slug": "bar" }))
    }

    /// Collects a list of Contract references into a HashSet keyed by
    /// the contract hash, so tests can assert set membership without
    /// relying on HashMap iteration order.
    fn hash_set<'a>(contracts: &[&'a Contract]) -> HashSet<&'a str> {
        contracts.iter().map(|c| c.hash()).collect()
    }

    // add_child

    #[test]
    fn add_child_registers_contract_in_all_indexes() {
        let mut parent = container();
        let child = sw_os("debian", "wheezy");
        let child_hash = child.hash().to_string();

        parent.add_child(child).unwrap();

        assert_eq!(parent.children.values().count(), 1);
        assert!(parent.children.get(&child_hash).is_some());
        let types: HashSet<&str> = parent.children.types().collect();
        assert_eq!(types, HashSet::from(["sw.os"]));
    }

    #[test]
    fn add_child_two_different_types() {
        let mut parent = container();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        parent.add_child(sw_blob("nodejs", "4.8.0")).unwrap();

        assert_eq!(parent.children.values().count(), 2);
        let types: HashSet<&str> = parent.children.types().collect();
        assert_eq!(types, HashSet::from(["sw.os", "sw.blob"]));
    }

    #[test]
    fn add_child_dedupes_on_hash() {
        let mut parent = container();
        let child = sw_os("debian", "wheezy");
        parent.add_child(child.clone()).unwrap();
        let first_hash = parent.hash().to_string();
        parent.add_child(child).unwrap();

        assert_eq!(parent.children.values().count(), 1);
        assert_eq!(parent.hash(), first_hash);
    }

    #[test]
    fn add_child_same_type_different_slug() {
        let mut parent = container();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        parent.add_child(sw_os("fedora", "25")).unwrap();

        assert_eq!(parent.children.values().count(), 2);
        let types: HashSet<&str> = parent.children.types().collect();
        assert_eq!(types, HashSet::from(["sw.os"]));
    }

    #[test]
    fn add_child_same_slug_different_versions() {
        let mut parent = container();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        parent.add_child(sw_os("debian", "jessie")).unwrap();

        assert_eq!(parent.children.values().count(), 2);
    }

    #[test]
    fn add_child_rehashes_parent_by_default() {
        let mut parent = container();
        let original = parent.hash().to_string();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        assert_ne!(parent.hash(), original);
    }

    #[test]
    fn add_child_serializes_single_child_tree() {
        let mut parent = container();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        let tree = serde_json::to_value(&parent).unwrap();
        assert_eq!(
            tree["children"],
            json!({
                "sw": {
                    "os": {
                        "type": "sw.os",
                        "slug": "debian",
                        "version": "wheezy",
                        "name": "debian wheezy"
                    }
                }
            })
        );
    }

    // add_children

    #[test]
    fn add_children_adds_multiple() {
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy"), sw_os("debian", "jessie")])
            .unwrap();
        assert_eq!(parent.children.values().count(), 2);
    }

    #[test]
    fn add_children_dedupes_duplicates_in_batch() {
        let mut parent = container();
        let child = sw_os("debian", "wheezy");
        parent
            .add_children(vec![child.clone(), child.clone(), child])
            .unwrap();
        assert_eq!(parent.children.values().count(), 1);
    }

    #[test]
    fn add_children_empty_batch_is_noop() {
        let mut parent = container();
        let original = parent.hash().to_string();
        parent.add_children(Vec::<Contract>::new()).unwrap();
        assert_eq!(parent.hash(), original);
        assert!(parent.children.is_empty());
    }

    #[test]
    fn add_children_preserves_insertion_order_for_same_slug() {
        // The serialized children array preserves insertion order, so two
        // parents given the same same-slug children in a different order
        // serialize to different `raw.children` and are not equal.
        let mut a = container();
        a.add_children(vec![sw_os("debian", "wheezy"), sw_os("debian", "jessie")])
            .unwrap();
        let mut b = container();
        b.add_children(vec![sw_os("debian", "jessie"), sw_os("debian", "wheezy")])
            .unwrap();
        assert_ne!(a, b, "children_tree::build preserves insertion order");

        // The same insertion order yields equal contracts.
        let mut c = container();
        c.add_children(vec![sw_os("debian", "wheezy"), sw_os("debian", "jessie")])
            .unwrap();
        assert_eq!(a, c);
    }

    #[test]
    fn add_child_duplicate_leaves_hash_cell_empty() {
        // `ContractIndex::insert_all` returns false for an all-duplicate batch, and
        // `add_child` uses the return value to skip `rebuild` — so a
        // duplicate insertion must not invalidate the already-computed
        // hash. We prove it by observing the cached hash stays stable
        // across a duplicate add.
        let mut parent = container();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        let before = parent.hash().to_string();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        assert_eq!(parent.hash(), before);
    }

    #[test]
    fn add_children_all_duplicates_skips_rebuild() {
        let mut parent = container();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        let before = parent.hash().to_string();
        parent
            .add_children(vec![sw_os("debian", "wheezy"), sw_os("debian", "wheezy")])
            .unwrap();
        assert_eq!(parent.hash(), before);
    }

    #[test]
    fn add_children_mixed_batch_rebuilds_once() {
        let mut parent = container();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        let before = parent.hash().to_string();
        // One duplicate, one new contract — rebuild should still run
        // exactly once at the end (observable only by the hash
        // changing to reflect the new child).
        parent
            .add_children(vec![sw_os("debian", "wheezy"), sw_os("fedora", "25")])
            .unwrap();
        assert_ne!(parent.hash(), before);
        assert_eq!(parent.children.values().count(), 2);
    }

    // remove_child

    #[test]
    fn remove_child_removes_matching_contract() {
        let mut parent = container();
        let c1 = sw_os("debian", "wheezy");
        let c2 = sw_os("debian", "jessie");
        let c3 = sw_os("fedora", "25");
        parent
            .add_children(vec![c1.clone(), c2.clone(), c3.clone()])
            .unwrap();
        parent.remove_child(&c2);

        let mut expected = container();
        expected.add_children(vec![c1, c3]).unwrap();
        assert_eq!(parent, expected);
    }

    #[test]
    fn remove_child_ignores_unknown_contract() {
        let mut parent = container();
        let c1 = sw_os("debian", "wheezy");
        parent.add_child(c1.clone()).unwrap();
        let before = parent.hash().to_string();
        parent.remove_child(&sw_blob("nodejs", "4.8.0"));
        assert_eq!(parent.hash(), before);
    }

    #[test]
    fn remove_child_cleans_up_empty_slug_entry() {
        // When removing the last child of a slug, the slug entry should
        // be removed from by_type_slug. Verified indirectly via round-trip
        // equality with a container that was never told about wheezy.
        let mut parent = container();
        let wheezy = sw_os("debian", "wheezy");
        let fedora = sw_os("fedora", "25");
        parent
            .add_children(vec![wheezy.clone(), fedora.clone()])
            .unwrap();
        parent.remove_child(&wheezy);

        let mut expected = container();
        expected.add_child(fedora).unwrap();
        assert_eq!(parent, expected);
    }

    #[test]
    fn remove_child_cleans_up_empty_type_entry() {
        let mut parent = container();
        let os = sw_os("debian", "wheezy");
        let blob = sw_blob("nodejs", "4.8.0");
        parent.add_children(vec![os.clone(), blob.clone()]).unwrap();
        parent.remove_child(&os);

        let mut expected = container();
        expected.add_child(blob).unwrap();
        assert_eq!(parent, expected);

        let remaining_types: HashSet<&str> = parent.children.types().collect();
        assert_eq!(remaining_types, HashSet::from(["sw.blob"]));
    }

    #[test]
    fn remove_child_with_aliases() {
        let mut parent = container();
        let rpi = contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi",
            "name": "Raspberry Pi",
            "aliases": ["rpi", "raspberry-pi"]
        }));
        let blob = sw_blob("nodejs", "4.8.0");
        parent
            .add_children(vec![rpi.clone(), blob.clone()])
            .unwrap();
        parent.remove_child(&rpi);

        let mut expected = container();
        expected.add_child(blob).unwrap();
        assert_eq!(parent, expected);
    }

    #[test]
    fn remove_child_with_aliases_keeps_sibling_aliased_contract() {
        let mut parent = container();
        let nuc = contract(json!({
            "type": "hw.device-type",
            "slug": "intel-nuc",
            "name": "Intel NUC",
            "aliases": ["nuc"]
        }));
        let rpi = contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi",
            "name": "Raspberry Pi",
            "aliases": ["rpi", "raspberry-pi"]
        }));
        parent.add_children(vec![nuc.clone(), rpi.clone()]).unwrap();
        parent.remove_child(&rpi);

        let mut expected = container();
        expected.add_child(nuc).unwrap();
        assert_eq!(parent, expected);
    }

    #[test]
    fn remove_child_rehashes_parent_by_default() {
        let mut parent = container();
        let c1 = sw_os("debian", "wheezy");
        let c2 = sw_os("debian", "jessie");
        parent.add_children(vec![c1.clone(), c2]).unwrap();
        let before = parent.hash().to_string();
        parent.remove_child(&c1);
        assert_ne!(parent.hash(), before);
    }

    #[test]
    fn remove_child_last_child_clears_children_tree() {
        let mut parent = container();
        let c = sw_os("debian", "wheezy");
        parent.add_child(c.clone()).unwrap();
        parent.remove_child(&c);
        assert!(parent.raw.body.children.is_none());
        assert!(parent.children.is_empty());
    }

    // get_child_by_hash

    #[test]
    fn get_child_by_hash_returns_direct_child() {
        let mut parent = container();
        let child = sw_os("debian", "wheezy");
        let child_hash = child.hash().to_string();
        parent.add_child(child.clone()).unwrap();

        let found = parent.get_child_by_hash(&child_hash).unwrap();
        assert_eq!(found, &child);
    }

    #[test]
    fn get_child_by_hash_returns_none_for_unknown_hash() {
        let parent = container();
        assert!(parent.get_child_by_hash("nonexistent").is_none());
    }

    #[test]
    fn get_child_by_hash_is_non_recursive() {
        // Only direct children are looked up — nested children must be
        // reached via their parent's own get_child_by_hash.
        let mut grandchild_parent = sw_os("debian", "wheezy");
        let grandchild = sw_blob("nodejs", "4.8.0");
        let grandchild_hash = grandchild.hash().to_string();
        grandchild_parent.add_child(grandchild).unwrap();

        let mut root = container();
        root.add_child(grandchild_parent).unwrap();

        assert!(root.get_child_by_hash(&grandchild_hash).is_none());
    }

    // get_children

    #[test]
    fn get_children_empty() {
        let parent = container();
        assert!(parent.get_children().is_empty());
    }

    #[test]
    fn get_children_single_child() {
        let mut parent = container();
        let child = sw_os("debian", "wheezy");
        parent.add_child(child.clone()).unwrap();
        let result = parent.get_children();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], &child);
    }

    #[test]
    fn get_children_multiple_different_slugs() {
        let mut parent = container();
        let a = sw_os("debian", "wheezy");
        let b = sw_os("fedora", "25");
        parent.add_children(vec![a.clone(), b.clone()]).unwrap();
        let children = parent.get_children();
        assert_eq!(children.len(), 2);
        assert_eq!(hash_set(&children), hash_set(&[&a, &b]));
    }

    #[test]
    fn get_children_multiple_same_slug() {
        let mut parent = container();
        let a = sw_os("debian", "wheezy");
        let b = sw_os("debian", "jessie");
        parent.add_children(vec![a.clone(), b.clone()]).unwrap();
        let children = parent.get_children();
        assert_eq!(children.len(), 2);
        assert_eq!(hash_set(&children), hash_set(&[&a, &b]));
    }

    #[test]
    fn get_children_filtered_by_one_type() {
        let mut parent = container();
        let os = sw_os("debian", "wheezy");
        let blob = sw_blob("nodejs", "4.8.0");
        parent.add_children(vec![os.clone(), blob]).unwrap();
        let result = parent.get_children_filtered(&["sw.os"]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], &os);
    }

    #[test]
    fn get_children_filtered_by_two_types() {
        let mut parent = container();
        let os = sw_os("debian", "wheezy");
        let blob = sw_blob("nodejs", "4.8.0");
        let dt = contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi",
            "name": "Raspberry Pi"
        }));
        parent
            .add_children(vec![os.clone(), blob.clone(), dt])
            .unwrap();
        let result = parent.get_children_filtered(&["sw.os", "sw.blob"]);
        assert_eq!(result.len(), 2);
        assert_eq!(hash_set(&result), hash_set(&[&os, &blob]));
    }

    #[test]
    fn get_children_filtered_ignores_unknown_types() {
        let mut parent = container();
        let os = sw_os("debian", "wheezy");
        let blob = sw_blob("nodejs", "4.8.0");
        parent.add_children(vec![os.clone(), blob]).unwrap();
        let result = parent.get_children_filtered(&["sw.os", "hello"]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], &os);
    }

    #[test]
    fn get_children_filtered_empty_when_no_match() {
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy"), sw_blob("nodejs", "4.8.0")])
            .unwrap();
        assert!(parent.get_children_filtered(&["hello", "world"]).is_empty());
    }

    #[test]
    fn get_children_returns_each_aliased_contract_once() {
        let mut parent = container();
        let blob = sw_blob("nodejs", "4.8.0");
        let rpi = contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi",
            "name": "Raspberry Pi",
            "aliases": ["rpi", "raspberry-pi"]
        }));
        parent
            .add_children(vec![blob.clone(), rpi.clone()])
            .unwrap();
        let result = parent.get_children();
        assert_eq!(result.len(), 2);
        assert_eq!(hash_set(&result), hash_set(&[&blob, &rpi]));
    }

    #[test]
    fn get_children_recurses_into_nested() {
        let mut inner = sw_os("debian", "wheezy");
        let grand = sw_blob("nodejs", "4.8.0");
        inner.add_child(grand.clone()).unwrap();

        let mut parent = container();
        parent.add_child(inner.clone()).unwrap();

        let result = parent.get_children();
        assert_eq!(result.len(), 2);
        let hashes: HashSet<&str> = result.iter().map(|c| c.hash()).collect();
        assert!(hashes.contains(inner.hash()));
        assert!(hashes.contains(grand.hash()));
    }

    #[test]
    fn get_children_recurses_two_levels() {
        let mut lvl2 = sw_os("debian", "wheezy");
        let grand = sw_blob("nodejs", "4.8.0");
        lvl2.add_child(grand.clone()).unwrap();

        let mut lvl1 = contract(json!({
            "type": "hw.device-type",
            "slug": "artik10",
            "name": "Artik 10"
        }));
        lvl1.add_child(lvl2.clone()).unwrap();

        let mut root = container();
        root.add_child(lvl1.clone()).unwrap();

        let result = root.get_children();
        assert_eq!(result.len(), 3);
        let hashes: HashSet<&str> = result.iter().map(|c| c.hash()).collect();
        assert!(hashes.contains(lvl1.hash()));
        assert!(hashes.contains(lvl2.hash()));
        assert!(hashes.contains(grand.hash()));
    }

    #[test]
    fn get_children_filter_returns_nested_matches() {
        let mut inner = sw_os("debian", "wheezy");
        let grand = sw_blob("nodejs", "4.8.0");
        inner.add_child(grand.clone()).unwrap();

        let mut parent = container();
        parent.add_child(inner).unwrap();

        let result = parent.get_children_filtered(&["sw.blob"]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].get_type(), "sw.blob");
        assert_eq!(result[0].hash(), grand.hash());
    }

    // get_children_by_type

    #[test]
    fn get_children_by_type_returns_matching_contracts() {
        let mut parent = container();
        let a = sw_os("debian", "wheezy");
        let b = sw_os("debian", "jessie");
        let c = sw_os("fedora", "25");
        let d = sw_blob("nodejs", "4.8.0");
        parent
            .add_children(vec![a.clone(), b.clone(), c.clone(), d])
            .unwrap();
        let result = parent.get_children_by_type("sw.os");
        assert_eq!(result.len(), 3);
        assert_eq!(hash_set(&result), hash_set(&[&a, &b, &c]));
    }

    #[test]
    fn get_children_by_type_stable_across_calls() {
        let mut parent = container();
        parent
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                sw_blob("nodejs", "4.8.0"),
            ])
            .unwrap();
        let r1 = parent.get_children_by_type("sw.os");
        let r2 = parent.get_children_by_type("sw.os");
        assert_eq!(r1.len(), r2.len());
        assert_eq!(hash_set(&r1), hash_set(&r2));
    }

    #[test]
    fn get_children_by_type_empty_for_unknown_type() {
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        assert!(parent.get_children_by_type("arch.sw").is_empty());
    }

    #[test]
    fn get_children_by_type_returns_aliased_contract_once() {
        let mut parent = container();
        let rpi = contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi",
            "name": "Raspberry Pi",
            "aliases": ["rpi", "raspberry-pi"]
        }));
        parent
            .add_children(vec![sw_blob("nodejs", "4.8.0"), rpi.clone()])
            .unwrap();
        let result = parent.get_children_by_type("hw.device-type");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], &rpi);
    }

    // get_children_types

    /// Collects the result of [`Contract::get_children_types`] into a
    /// `HashSet` for order-independent comparisons in assertions.
    fn children_type_set(c: &Contract) -> HashSet<String> {
        c.get_children_types().into_iter().collect()
    }

    #[test]
    fn get_children_types_empty_set_when_no_children() {
        let parent = container();
        assert!(parent.get_children_types().is_empty());
    }

    #[test]
    fn get_children_types_single_type_for_one_child() {
        let mut parent = container();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        assert_eq!(children_type_set(&parent), HashSet::from(["sw.os".into()]));
    }

    #[test]
    fn get_children_types_dedupes_same_type() {
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy"), sw_os("debian", "jessie")])
            .unwrap();
        assert_eq!(children_type_set(&parent), HashSet::from(["sw.os".into()]));
    }

    #[test]
    fn get_children_types_union_of_all() {
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy"), sw_blob("nodejs", "4.8.0")])
            .unwrap();
        assert_eq!(
            children_type_set(&parent),
            HashSet::from(["sw.os".into(), "sw.blob".into()])
        );
    }

    #[test]
    fn get_children_types_updates_when_adding() {
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        parent
            .add_children(vec![sw_blob("nodejs", "4.8.0")])
            .unwrap();
        assert_eq!(
            children_type_set(&parent),
            HashSet::from(["sw.os".into(), "sw.blob".into()])
        );
    }

    #[test]
    fn get_children_types_recurses_into_nested_children() {
        let mut inner = sw_os("debian", "wheezy");
        inner.add_child(sw_blob("nodejs", "4.8.0")).unwrap();

        let mut parent = container();
        parent.add_child(inner).unwrap();

        assert_eq!(
            children_type_set(&parent),
            HashSet::from(["sw.os".into(), "sw.blob".into()])
        );
    }

    #[test]
    fn get_children_types_recurses_two_levels() {
        let mut lvl2 = sw_os("debian", "wheezy");
        lvl2.add_child(sw_blob("nodejs", "4.8.0")).unwrap();

        let mut lvl1 = contract(json!({
            "type": "hw.device-type",
            "slug": "artik10",
            "name": "Artik 10"
        }));
        lvl1.add_child(lvl2).unwrap();

        let mut root = container();
        root.add_child(lvl1).unwrap();

        assert_eq!(
            children_type_set(&root),
            HashSet::from(["hw.device-type".into(), "sw.os".into(), "sw.blob".into()])
        );
    }

    #[test]
    fn get_children_types_returns_deduplicated_vec() {
        // Sanity check: the public API returns a Vec whose length equals
        // its HashSet cardinality (i.e. no duplicates).
        let mut parent = container();
        parent
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                sw_blob("nodejs", "4.8.0"),
            ])
            .unwrap();
        let vec = parent.get_children_types();
        let set: HashSet<&str> = vec.iter().map(String::as_str).collect();
        assert_eq!(vec.len(), set.len(), "vec must be deduplicated");
        assert_eq!(vec.len(), 2);
    }

    // Serialization round trip with multiple children

    #[test]
    fn round_trip_with_multi_child_same_slug_tree() {
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy"), sw_os("debian", "jessie")])
            .unwrap();
        let json = serde_json::to_value(&parent).unwrap();
        let reconstructed: Contract = serde_json::from_value(json).unwrap();
        assert_eq!(parent, reconstructed);
    }

    // ── children tree conflicts ──────────────────────────────────────────

    /// A child of type `sw` needs a leaf where a child of type `sw.os`
    /// needs a branch.
    #[test]
    fn deserialize_rejects_children_with_overlapping_types() {
        let err = serde_json::from_value::<Contract>(json!({
            "type": "meta.universe",
            "slug": "universe",
            "children": [
                { "type": "sw", "slug": "a" },
                { "type": "sw.os", "slug": "b" }
            ]
        }))
        .unwrap_err();

        assert!(err.to_string().contains("overlapping child types"), "{err}");
    }

    #[test]
    fn add_child_rejects_a_conflicting_type() {
        let mut parent = container();
        parent
            .add_child(contract(json!({ "type": "sw", "slug": "a" })))
            .unwrap();
        let before = serde_json::to_value(&parent).unwrap();
        let hash = parent.hash().to_string();

        let err = parent
            .add_child(contract(json!({ "type": "sw.os", "slug": "b" })))
            .unwrap_err();

        assert!(matches!(err, Error::OverlappingChildTypes { .. }), "{err}");
        assert_eq!(parent.get_children().len(), 1);
        assert_eq!(serde_json::to_value(&parent).unwrap(), before);
        assert_eq!(parent.hash(), hash, "a rejected child must not rehash");
    }

    #[test]
    fn add_children_rejects_a_conflicting_batch() {
        let mut parent = container();
        parent.add_child(sw_os("debian", "wheezy")).unwrap();
        let before = serde_json::to_value(&parent).unwrap();

        let err = parent
            .add_children(vec![
                sw_blob("nodejs", "4.8.0"),
                contract(json!({ "type": "sw", "slug": "a" })),
            ])
            .unwrap_err();

        assert!(matches!(err, Error::OverlappingChildTypes { .. }), "{err}");
        assert_eq!(
            parent.get_children().len(),
            1,
            "the whole batch must be rejected, not just the offending child"
        );
        assert_eq!(serde_json::to_value(&parent).unwrap(), before);
    }

    /// The type is rejected whether or not `sw.os` already has siblings.
    #[test]
    fn add_child_rejects_a_type_that_extends_another_childs_type() {
        for existing in [
            vec![sw_os("debian", "wheezy")],
            vec![sw_os("debian", "wheezy"), sw_os("fedora", "25")],
        ] {
            let count = existing.len();
            let mut parent = container();
            parent.add_children(existing).unwrap();
            let before = serde_json::to_value(&parent).unwrap();
            let hash = parent.hash().to_string();

            let err = parent
                .add_child(contract(json!({ "type": "sw.os.kernel", "slug": "linux" })))
                .unwrap_err();

            assert!(
                matches!(
                    &err,
                    Error::OverlappingChildTypes { outer, inner }
                        if outer == "sw.os" && inner == "sw.os.kernel"
                ),
                "{count} existing children: {err}"
            );
            assert_eq!(parent.get_children().len(), count);
            assert_eq!(serde_json::to_value(&parent).unwrap(), before);
            assert_eq!(parent.hash(), hash, "a rejected child must not rehash");
        }
    }

    /// The last child of a type moves from `type.slug` up to `type`.
    #[test]
    fn remove_child_collapses_a_type_to_a_leaf() {
        let fedora = sw_os("fedora", "25");
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy"), fedora.clone()])
            .unwrap();

        parent.remove_child(&fedora);

        let mut expected = container();
        expected.add_child(sw_os("debian", "wheezy")).unwrap();
        assert_eq!(parent, expected);
        assert_eq!(
            serde_json::to_value(&parent).unwrap()["children"]["sw"]["os"]["slug"],
            "debian",
            "the sole remaining child moves up to the type path"
        );
    }

    /// A dotted slug is one key in the children tree, not a path.
    #[test]
    fn a_dotted_slug_stays_one_key_in_the_tree() {
        let mut parent = container();
        parent
            .add_children(vec![
                contract(json!({ "type": "sw.os", "slug": "node.js" })),
                contract(json!({ "type": "sw.os", "slug": "debian." })),
            ])
            .unwrap();

        let json = serde_json::to_value(&parent).unwrap();
        assert_eq!(
            json.pointer("/children/sw/os/node.js/slug").unwrap(),
            "node.js"
        );

        let round: Contract = serde_json::from_value(json).unwrap();
        assert_eq!(round, parent);
    }

    /// A child is rejected for having no slug whether or not it has
    /// siblings of its type.
    #[test]
    fn every_child_needs_a_slug() {
        for siblings in [
            vec![json!({ "type": "sw.os" })],
            vec![
                json!({ "type": "sw.os" }),
                json!({ "type": "sw.os", "slug": "debian" }),
            ],
        ] {
            let count = siblings.len();
            let err = serde_json::from_value::<Contract>(json!({
                "type": "meta.universe",
                "slug": "universe",
                "children": siblings
            }))
            .unwrap_err();

            assert!(
                err.to_string().contains("slug missing for child of type"),
                "{count} children: {err}"
            );
        }
    }

    /// Aliases are additional names for a slug, not a replacement.
    #[test]
    fn an_alias_does_not_substitute_for_a_childs_slug() {
        let err = serde_json::from_value::<Contract>(json!({
            "type": "meta.universe",
            "slug": "universe",
            "children": [{ "type": "sw.os", "aliases": ["deb"] }]
        }))
        .unwrap_err();

        assert!(
            err.to_string().contains("slug missing for child of type"),
            "{err}"
        );
    }

    /// Only children need a slug.
    #[test]
    fn a_slugless_contract_can_still_be_a_parent() {
        let c = contract(json!({
            "type": "meta.context",
            "children": [{ "type": "sw.os", "slug": "debian" }]
        }));

        assert_eq!(c.get_slug(), None);
        assert_eq!(c.get_children().len(), 1);
    }

    /// A rejected child leaves neither the index nor the serialized tree
    /// holding it.
    #[test]
    fn conflicting_children_are_never_silently_dropped() {
        let mut parent = container();
        parent
            .add_child(contract(json!({ "type": "sw.os", "slug": "b" })))
            .unwrap();

        // `sw` with slug `os` claims the key `sw.os` already holds.
        let err = parent
            .add_child(contract(json!({ "type": "sw", "slug": "os" })))
            .unwrap_err();

        assert!(matches!(err, Error::OverlappingChildTypes { .. }), "{err}");
        assert_eq!(parent.get_children().len(), 1);
        assert_eq!(
            children_tree::into_all(parent.raw.body.children.clone().unwrap()).len(),
            1
        );
    }

    // ── find_children ────────────────────────────────────────────────────

    /// Constructs a simple [`Matcher`] from a type / slug / version
    /// triple. `slug` and `version` are left out when `None`. The
    /// returned matcher has no `data` payload — use
    /// [`matcher_with_data`] for tests that need the deep-partial match
    /// path.
    fn matcher(type_: &str, slug: Option<&str>, version: Option<&str>) -> Matcher {
        let mut m = Matcher::new(type_);
        if let Some(slug) = slug {
            m = m.with_slug(slug);
        }
        if let Some(version) = version {
            m = m.with_version(version);
        }
        m
    }

    /// Constructs a [`Matcher`] for a target type with an explicit
    /// `data` payload. Used by tests that exercise the
    /// deep-partial-match predicate against nested child data.
    fn matcher_with_data(type_: &str, data: Value) -> Matcher {
        Matcher::new(type_).with_data(data)
    }

    // find_children

    #[test]
    fn find_children_nothing_for_unknown_type() {
        let mut parent = container();
        parent
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                sw_blob("nodejs", "4.8.0"),
            ])
            .unwrap();
        let m = matcher("non-existent-type", None, None);
        assert!(parent.find_children(&m).is_empty());
    }

    #[test]
    fn find_children_nothing_for_unknown_type_with_slug() {
        let mut parent = container();
        parent
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                sw_blob("nodejs", "4.8.0"),
            ])
            .unwrap();
        let m = matcher("non-existent-type", Some("debian"), None);
        assert!(parent.find_children(&m).is_empty());
    }

    #[test]
    fn find_children_by_type_and_slug() {
        let mut parent = container();
        let a = sw_os("debian", "wheezy");
        let b = sw_os("debian", "jessie");
        let c = sw_os("fedora", "25");
        let d = sw_blob("nodejs", "4.8.0");
        parent
            .add_children(vec![a.clone(), b, c.clone(), d])
            .unwrap();

        let m = matcher("sw.os", Some("fedora"), None);
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], &c);
    }

    #[test]
    fn find_children_by_type_and_data_partial_match() {
        // A `data` pattern on the matcher narrows the result set
        // beyond what the `(type, slug)` index provides: only the
        // child whose own `data` is a superset of the matcher
        // pattern is returned.
        let mut parent = container();
        let armv7 = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy",
            "data": { "arch": "armv7hf" }
        }));
        let aarch64 = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "jessie",
            "data": { "arch": "aarch64" }
        }));
        parent.add_children(vec![armv7.clone(), aarch64]).unwrap();

        let m = matcher_with_data("sw.os", json!({ "arch": "armv7hf" }));
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0], &armv7);
    }

    #[test]
    fn find_children_multiple_of_one_type() {
        let mut parent = container();
        let a = sw_os("debian", "wheezy");
        let b = sw_os("debian", "jessie");
        let c = sw_os("fedora", "25");
        let d = sw_blob("nodejs", "4.8.0");
        parent
            .add_children(vec![a.clone(), b.clone(), c.clone(), d])
            .unwrap();

        let m = matcher("sw.os", None, None);
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 3);
        assert_eq!(hash_set(&result), hash_set(&[&a, &b, &c]));
    }

    #[test]
    fn find_children_by_alias() {
        // The matcher's slug is an alias of the target contract.
        // Because `ContractIndex` registers every alias under the
        // same `(type, slug)` entry at insertion time, the index
        // lookup still resolves to the canonical contract.
        let mut parent = container();
        let rpi2 = contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi2",
            "name": "Raspberry Pi 2",
            "aliases": ["rpi2", "raspberry-pi2"]
        }));
        let rpi = contract(json!({
            "type": "hw.device-type",
            "slug": "raspberrypi",
            "name": "Raspberry Pi",
            "aliases": ["rpi", "raspberry-pi"]
        }));
        parent.add_children(vec![rpi2, rpi.clone()]).unwrap();

        let m = matcher("hw.device-type", Some("rpi"), None);
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].hash(), rpi.hash());
    }

    #[test]
    fn find_children_nested_by_type_and_slug() {
        let mut wheezy = sw_os("debian", "wheezy");
        let nodejs = sw_blob("nodejs", "4.8.0");
        wheezy.add_child(nodejs.clone()).unwrap();

        let mut parent = container();
        parent
            .add_children(vec![wheezy, sw_os("debian", "jessie")])
            .unwrap();

        let m = matcher("sw.blob", Some("nodejs"), None);
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].hash(), nodejs.hash());
    }

    #[test]
    fn find_children_nested_by_type_and_version_range() {
        // Two `sw.blob` children under different siblings: one
        // above the requested semver range, one below. The range
        // filter must let the 4.8.0 blob through and reject the
        // 3.14.0 blob.
        let mut wheezy = sw_os("debian", "wheezy");
        let nodejs_new = sw_blob("nodejs", "4.8.0");
        wheezy.add_child(nodejs_new.clone()).unwrap();

        let mut jessie = sw_os("debian", "jessie");
        let nodejs_old = sw_blob("nodejs", "3.14.0");
        jessie.add_child(nodejs_old.clone()).unwrap();

        let mut parent = container();
        parent.add_children(vec![wheezy, jessie]).unwrap();

        let m = matcher("sw.blob", None, Some(">=4.0.0"));
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].hash(), nodejs_new.hash());

        // And the inverse range pins the other direction: only
        // `nodejs_old` matches `<4.0.0`.
        let m_below = matcher("sw.blob", None, Some("<4.0.0"));
        let result_below = parent.find_children(&m_below);
        assert_eq!(result_below.len(), 1);
        assert_eq!(result_below[0].hash(), nodejs_old.hash());
    }

    #[test]
    fn find_children_nested_fails_on_wrong_slug() {
        let mut wheezy = sw_os("debian", "wheezy");
        let nodejs = sw_blob("nodejs", "4.8.0");
        wheezy.add_child(nodejs).unwrap();

        let mut parent = container();
        parent
            .add_children(vec![wheezy, sw_os("debian", "jessie")])
            .unwrap();

        let m = matcher("sw.blob", Some("other"), None);
        assert!(parent.find_children(&m).is_empty());
    }

    #[test]
    fn find_children_nested_fails_on_wrong_type() {
        let mut wheezy = sw_os("debian", "wheezy");
        let nodejs = sw_blob("nodejs", "4.8.0");
        wheezy.add_child(nodejs).unwrap();

        let mut parent = container();
        parent
            .add_children(vec![wheezy, sw_os("debian", "jessie")])
            .unwrap();

        let m = matcher("sw.os", Some("nodejs"), None);
        assert!(parent.find_children(&m).is_empty());
    }

    #[test]
    fn find_children_two_level_nested_by_type() {
        // A leaf `sw.blob` lives two levels down from `root`.
        // The matcher only carries the target type, so the
        // `has_only_type` fast path runs and every child under
        // `by_type["sw.blob"]` at any depth of the walk is
        // emitted.
        let mut lvl2 = sw_os("debian", "wheezy");
        let leaf = sw_blob("nodejs", "4.8.0");
        lvl2.add_child(leaf.clone()).unwrap();
        let mut lvl1 = contract(json!({
            "type": "hw.device-type",
            "slug": "artik10",
            "name": "Artik 10"
        }));
        lvl1.add_child(lvl2).unwrap();

        let mut root = container();
        root.add_child(lvl1).unwrap();

        let m = matcher("sw.blob", None, None);
        let result = root.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].hash(), leaf.hash());
    }

    #[test]
    fn find_children_nested_data_matcher() {
        // Arbitrary matching criteria live inside the matcher's
        // `data` payload, so the child must carry the same nesting
        // under its own `data` for the deep partial match to hit.
        let mut parent = container();
        let armv7 = contract(json!({
            "type": "hw.device-type",
            "slug": "artik10",
            "name": "Samsung Artik 10",
            "data": { "arch": "armv7hf" }
        }));
        let aarch64 = contract(json!({
            "type": "hw.device-type",
            "slug": "pine64",
            "name": "Pine A64",
            "data": { "arch": "aarch64" }
        }));
        parent.add_children(vec![armv7.clone(), aarch64]).unwrap();

        let m = matcher_with_data("hw.device-type", json!({ "arch": "armv7hf" }));
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].hash(), armv7.hash());
    }

    #[test]
    fn find_children_data_pattern_rejects_child_without_data() {
        // Regression guard for the `None`-guard on `child.body.data`:
        // a matcher carrying a non-trivial `data` pattern must reject
        // any child that has no `data` field at all, rather than
        // matching it against an implicit `Value::Null`.
        let mut parent = container();
        let with_data = contract(json!({
            "type": "hw.device-type",
            "slug": "artik10",
            "data": { "arch": "armv7hf" }
        }));
        let without_data = contract(json!({
            "type": "hw.device-type",
            "slug": "nodata"
        }));
        parent
            .add_children(vec![with_data.clone(), without_data])
            .unwrap();

        let m = matcher_with_data("hw.device-type", json!({ "arch": "armv7hf" }));
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].hash(), with_data.hash());
    }

    // find_children stability across mutations

    #[test]
    fn find_children_is_stable_across_calls() {
        // Running the same matcher twice on the same parent must
        // return the same result.
        let mut parent = container();
        let a = sw_os("debian", "wheezy");
        let b = sw_os("fedora", "25");
        parent.add_children(vec![a.clone(), b]).unwrap();

        let m = matcher("sw.os", Some("debian"), None);

        let first = {
            let refs = parent.find_children(&m);
            refs.iter()
                .map(|c| c.hash().to_string())
                .collect::<Vec<_>>()
        };
        let second = {
            let refs = parent.find_children(&m);
            refs.iter()
                .map(|c| c.hash().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(first.len(), 1);
        assert_eq!(first, second);
        assert_eq!(first[0], a.hash());
    }

    #[test]
    fn find_children_empty_result_is_still_stable() {
        // Searching for something that does not exist must still
        // return an empty Vec on every call.
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy"), sw_os("fedora", "25")])
            .unwrap();
        let m = matcher("sw.os", Some("alpine"), None);
        assert!(parent.find_children(&m).is_empty());
        assert!(parent.find_children(&m).is_empty());
    }

    #[test]
    fn find_children_reflects_additions() {
        // After add_child introduces a new matching contract, the
        // next search must include it.
        let mut parent = container();
        let a = sw_os("debian", "wheezy");
        parent.add_child(a.clone()).unwrap();

        let m = matcher("sw.os", None, None);
        let first: HashSet<String> = parent
            .find_children(&m)
            .iter()
            .map(|c| c.hash().to_string())
            .collect();
        assert_eq!(first.len(), 1);

        let b = sw_os("debian", "jessie");
        parent.add_child(b.clone()).unwrap();

        let second: HashSet<String> = parent
            .find_children(&m)
            .iter()
            .map(|c| c.hash().to_string())
            .collect();
        assert_eq!(second.len(), 2);
        assert!(second.contains(a.hash()));
        assert!(second.contains(b.hash()));
    }

    #[test]
    fn find_children_reflects_removals() {
        // Removing a previously matching contract must cause it to
        // disappear from the next search result.
        let mut parent = container();
        let a = sw_os("debian", "wheezy");
        let b = sw_os("debian", "jessie");
        parent.add_children(vec![a.clone(), b.clone()]).unwrap();

        let m = matcher("sw.os", None, None);
        let first: HashSet<String> = parent
            .find_children(&m)
            .iter()
            .map(|c| c.hash().to_string())
            .collect();
        assert_eq!(first.len(), 2);

        parent.remove_child(&b);

        let second: HashSet<String> = parent
            .find_children(&m)
            .iter()
            .map(|c| c.hash().to_string())
            .collect();
        assert_eq!(second.len(), 1);
        assert!(second.contains(a.hash()));
        assert!(!second.contains(b.hash()));
    }

    #[test]
    fn find_children_unaffected_by_failed_remove() {
        // `remove_child` of a contract that isn't present is a full
        // no-op; subsequent searches return the same result.
        let mut parent = container();
        let a = sw_os("debian", "wheezy");
        parent.add_child(a.clone()).unwrap();

        let m = matcher("sw.os", None, None);
        let _ = parent.find_children(&m);

        let other = sw_os("debian", "sid");
        parent.remove_child(&other);

        let second: HashSet<String> = parent
            .find_children(&m)
            .iter()
            .map(|c| c.hash().to_string())
            .collect();
        assert_eq!(second.len(), 1);
        assert!(second.contains(a.hash()));
    }

    #[test]
    fn find_children_results_are_scoped_by_type() {
        // Adding a contract of one type must not affect searches for
        // a different type.
        let mut parent = container();
        let os = sw_os("debian", "wheezy");
        let blob = sw_blob("nodejs", "4.8.0");
        parent.add_children(vec![os.clone(), blob.clone()]).unwrap();

        let m_os = matcher("sw.os", None, None);
        let m_blob = matcher("sw.blob", None, None);

        let _ = parent.find_children(&m_os);
        let _ = parent.find_children(&m_blob);

        parent.add_child(sw_os("debian", "jessie")).unwrap();
        let blob_result = parent.find_children(&m_blob);
        assert_eq!(blob_result.len(), 1);
        assert_eq!(blob_result[0].hash(), blob.hash());
    }

    #[test]
    fn find_children_reflects_subtree_insertions_of_other_types() {
        // Adding a new child whose own type is unrelated to a
        // previously searched target type but whose subtree carries
        // grandchildren of that target type must surface those
        // grandchildren in the next search.
        let mut root = container();
        let blob1 = sw_blob("nodejs", "4.8.0");
        root.add_children(vec![sw_os("debian", "wheezy"), blob1.clone()])
            .unwrap();

        let m = matcher("sw.blob", None, None);
        let first: HashSet<String> = root
            .find_children(&m)
            .iter()
            .map(|c| c.hash().to_string())
            .collect();
        assert_eq!(first.len(), 1);
        assert!(first.contains(blob1.hash()));

        // A new sw.os sibling that carries its own sw.blob grandchild.
        let mut jessie = sw_os("debian", "jessie");
        let blob2 = sw_blob("nodejs", "5.0.0");
        jessie.add_child(blob2.clone()).unwrap();
        root.add_child(jessie).unwrap();

        let second: HashSet<String> = root
            .find_children(&m)
            .iter()
            .map(|c| c.hash().to_string())
            .collect();
        assert_eq!(second.len(), 2);
        assert!(second.contains(blob1.hash()));
        assert!(second.contains(blob2.hash()));
    }

    #[test]
    fn find_children_known_type_unknown_slug_returns_empty() {
        // Type exists in the index but the slug does not. The
        // `(type, slug)` lookup yields an empty iterator and the
        // search walks no candidates.
        let mut parent = container();
        parent
            .add_children(vec![sw_os("debian", "wheezy"), sw_os("debian", "jessie")])
            .unwrap();

        let m = matcher("sw.os", Some("alpine"), None);
        assert!(parent.find_children(&m).is_empty());
        assert!(parent.find_children(&m).is_empty());
    }

    // list-form children

    #[test]
    fn children_list_found_by_type() {
        let mut parent = container();
        let ctx = contract(json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {
                    "type": "sw.os",
                    "slug": "debian",
                    "version": "wheezy"
                }
            ]
        }));
        parent.add_child(ctx).unwrap();

        let m = matcher("sw.os", None, None);
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].raw.kind.as_str(), "sw.os");
    }

    #[test]
    fn children_list_wrong_type_not_found() {
        let mut parent = container();
        let ctx = contract(json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {
                    "type": "sw.os",
                    "slug": "debian"
                }
            ]
        }));
        parent.add_child(ctx).unwrap();

        let m = matcher("sw.blob", None, None);
        assert!(parent.find_children(&m).is_empty());
    }

    #[test]
    fn children_list_found_by_type_and_slug() {
        let mut parent = container();
        let ctx = contract(json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {
                    "type": "sw.os",
                    "slug": "debian",
                    "version": "wheezy"
                }
            ]
        }));
        parent.add_child(ctx).unwrap();

        let m = matcher("sw.os", Some("debian"), None);
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].raw.kind.as_str(), "sw.os");
        assert_eq!(result[0].raw.body.slug.as_ref().unwrap().as_str(), "debian");
    }

    #[test]
    fn children_list_found_by_version_range() {
        let mut parent = container();
        let ctx = contract(json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {
                    "type": "sw.blob",
                    "slug": "nodejs",
                    "version": "4.8.0"
                }
            ]
        }));
        parent.add_child(ctx).unwrap();

        let m = matcher("sw.blob", None, Some(">=4.0.0"));
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].raw.kind.as_str(), "sw.blob");
    }

    #[test]
    fn children_list_version_range_miss() {
        let mut parent = container();
        let ctx = contract(json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {
                    "type": "sw.blob",
                    "slug": "nodejs",
                    "version": "3.0.0"
                }
            ]
        }));
        parent.add_child(ctx).unwrap();

        let m = matcher("sw.blob", None, Some(">=4.0.0"));
        assert!(parent.find_children(&m).is_empty());
    }

    #[test]
    fn children_list_multiple_same_type_stay_separate() {
        let mut parent = container();
        let ctx = contract(json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {
                    "type": "sw.blob",
                    "slug": "nodejs",
                    "version": "4.8.0"
                },
                {
                    "type": "sw.blob",
                    "slug": "nodejs",
                    "version": "5.0.0"
                }
            ]
        }));
        parent.add_child(ctx).unwrap();

        let m = matcher("sw.blob", None, None);
        let result = parent.find_children(&m);
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn children_list_on_root_are_indexed() {
        let root = contract(json!({
            "type": "meta.context",
            "slug": "root",
            "children": [
                {
                    "type": "sw.os",
                    "slug": "debian"
                }
            ]
        }));
        let m = matcher("sw.os", Some("debian"), None);
        let result = root.find_children(&m);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].raw.kind.as_str(), "sw.os");
    }

    // ── requirement satisfaction ─────────────────────────────────────────

    /// Minimal `hw.device-type` contract helper. Any matching
    /// criteria beyond type and slug must live inside `data` per the
    /// CUE schema; this helper intentionally only carries the
    /// identifier fields so tests that exercise deep-partial matching
    /// can layer their own `data` payload on top via the JSON
    /// literal.
    fn hw_device(slug: &str) -> Contract {
        contract(json!({
            "type": "hw.device-type",
            "slug": slug,
            "name": slug,
        }))
    }

    /// Builds a `sw.stack` contract with a requirement list. Used by
    /// the satisfaction tests to construct child contracts whose
    /// `requires` shape drives the conjunct walk.
    fn stack_with_requires(requires: Value) -> Contract {
        contract(json!({
            "type": "sw.stack",
            "slug": "nodejs",
            "name": "Node.js",
            "requires": requires,
        }))
    }

    // satisfies_child_contract

    #[test]
    fn satisfies_child_contract_empty_self_and_no_requirements_returns_true() {
        let container = container();
        let child = contract(json!({
            "type": "test",
            "slug": "foo",
            "name": "Foo",
            "version": "1.2.3"
        }));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_empty_self_with_requirements_returns_false() {
        let container = container();
        let child = stack_with_requires(json!([
            {"type": "sw.arch", "slug": "amd64"}
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_with_no_child_requirements_returns_true() {
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy"), sw_os("debian", "jessie")])
            .unwrap();
        let child = contract(json!({
            "type": "test",
            "slug": "foo",
            "name": "Foo",
            "version": "1.2.3"
        }));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_one_fulfilled_requirement_returns_true() {
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy"), sw_os("debian", "jessie")])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "debian", "version": "wheezy", "type": "sw.os"}
        ]));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_two_fulfilled_requirements_returns_true() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "debian", "version": "wheezy", "type": "sw.os"},
            {"slug": "artik10", "type": "hw.device-type"}
        ]));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_one_unfulfilled_requirement_returns_false() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "void", "type": "sw.os"}
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_one_of_two_unfulfilled_returns_false() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "void", "type": "sw.os"},
            {"slug": "artik10", "type": "hw.device-type"}
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_empty_disjunction_is_satisfied() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([ { "or": [] } ]));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_partial_not_operator_returns_false() {
        // `not` is violated if ANY negated disjunct has a match, so a
        // partial hit (fedora missing, debian present) still fails.
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        let child = stack_with_requires(json!([
            {
                "not": [
                    {"slug": "fedora", "type": "sw.os"},
                    {"slug": "debian", "type": "sw.os"}
                ]
            }
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_unfulfilled_not_operator_returns_false() {
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        let child = stack_with_requires(json!([
            {"not": [{"slug": "debian", "type": "sw.os"}]}
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_fulfilled_not_operator_returns_true() {
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        let child = stack_with_requires(json!([
            {"not": [{"slug": "foo-bar", "type": "sw.os"}]}
        ]));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_empty_not_operator_is_satisfied() {
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        let child = stack_with_requires(json!([ {"not": []} ]));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_two_unfulfilled_returns_false() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "void", "type": "sw.os"},
            {"slug": "raspberry-pi", "type": "hw.device-type"}
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_one_fulfilled_disjunction_returns_true() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {"or": [{"slug": "debian", "type": "sw.os"}]}
        ]));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_mixed_disjunction_returns_true() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {
                "or": [
                    {"slug": "debian", "type": "sw.os"},
                    {"slug": "void", "type": "sw.os"}
                ]
            }
        ]));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_one_unfulfilled_disjunction_returns_false() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {"or": [{"slug": "void", "type": "sw.os"}]}
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_empty_disjunction_and_unfulfilled_returns_false() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {"or": []},
            {"slug": "void", "type": "sw.os"}
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_fulfilled_disjunction_and_unfulfilled_returns_false() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {
                "or": [
                    {"type": "sw.os", "slug": "void"},
                    {"type": "sw.os", "slug": "debian"}
                ]
            },
            {"slug": "raspberry-pi", "type": "hw.device-type"}
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_types_filter_limits_evaluation() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        // Requires `test` type that doesn't exist; only `sw.os` is
        // evaluated so the `test` requirement is skipped.
        let child = stack_with_requires(json!([
            {"slug": "debian", "type": "sw.os"},
            {"slug": "hello", "type": "test"}
        ]));
        let allowed: &[&str] = &["sw.os"];
        assert!(container.satisfies_child_contract(&child, Some(allowed)));
    }

    #[test]
    fn satisfies_child_contract_types_filter_allows_multiple_types() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "debian", "type": "sw.os"},
            {
                "or": [
                    {"type": "hw.device-type", "slug": "artik10"},
                    {"type": "hw.device-type", "slug": "raspberry-pi"}
                ]
            },
            {"slug": "hello", "type": "test"}
        ]));
        let allowed: &[&str] = &["sw.os", "hw.device-type"];
        assert!(container.satisfies_child_contract(&child, Some(allowed)));
    }

    #[test]
    fn satisfies_child_contract_types_filter_with_unfulfilled_requirement_returns_false() {
        let mut container = container();
        container
            .add_children(vec![
                sw_os("debian", "wheezy"),
                sw_os("debian", "jessie"),
                hw_device("artik10"),
            ])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "void", "type": "sw.os"}
        ]));
        let allowed: &[&str] = &["sw.os"];
        assert!(!container.satisfies_child_contract(&child, Some(allowed)));
    }

    #[test]
    fn satisfies_child_contract_unfulfilled_disjunction_of_non_selected_type_returns_true() {
        // Every disjunct targets a type not in the allowed set, so
        // the filtered disjunction is empty and trivially satisfied.
        let mut container = container();
        container.add_children(vec![hw_device("artik10")]).unwrap();
        let child = contract(json!({
            "type": "sw.os",
            "slug": "debian",
            "name": "Debian",
            "requires": [
                {
                    "or": [
                        {"type": "hw.device-type", "slug": "intel-edison"},
                        {"type": "hw.device-type", "slug": "raspberry-pi"}
                    ]
                }
            ]
        }));
        let allowed: &[&str] = &["arch.sw"];
        assert!(container.satisfies_child_contract(&child, Some(allowed)));
    }

    #[test]
    fn satisfies_child_contract_composite_context_two_requirements() {
        // A composite child contract brings its own children into the
        // conjunct set via the recursive `getChildren` walk.
        let mut container = container();

        let composite = contract(json!({
            "type": "meta.composite",
            "slug": "test",
            "children": {
                "sw.os": {"type": "sw.os", "slug": "debian", "version": "wheezy"},
                "arch.sw": {"type": "arch.sw", "slug": "amd64", "version": "1"}
            }
        }));
        container.add_child(composite).unwrap();

        let child = stack_with_requires(json!([
            {"slug": "debian", "type": "sw.os"},
            {
                "or": [
                    {"slug": "amd64", "type": "arch.sw"},
                    {"slug": "i386", "type": "arch.sw"}
                ]
            }
        ]));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_capabilities_via_children() {
        // A context contract declaring its capabilities as children
        // must satisfy the child's requirements via `find_children`.
        let mut container = container();
        let ctx = contract(json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {"type": "sw.os", "slug": "debian", "version": "wheezy"},
                {"type": "arch.sw", "slug": "amd64", "version": "1"}
            ]
        }));
        container.add_child(ctx).unwrap();

        let child = stack_with_requires(json!([
            {"slug": "debian", "type": "sw.os"},
            {
                "or": [
                    {"slug": "amd64", "type": "arch.sw"},
                    {"slug": "i386", "type": "arch.sw"}
                ]
            }
        ]));
        assert!(container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_capabilities_with_types_filter_returns_true() {
        // The context only provides `sw.os`; the `arch.sw`
        // disjunction is ignored because only `sw.os` is in scope.
        let mut container = container();
        let ctx = contract(json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {"type": "sw.os", "slug": "debian", "version": "wheezy"}
            ]
        }));
        container.add_child(ctx).unwrap();

        let child = stack_with_requires(json!([
            {"slug": "debian", "type": "sw.os"},
            {
                "or": [
                    {"slug": "amd64", "type": "arch.sw"},
                    {"slug": "i386", "type": "arch.sw"}
                ]
            }
        ]));
        let allowed: &[&str] = &["sw.os"];
        assert!(container.satisfies_child_contract(&child, Some(allowed)));
    }

    #[test]
    fn satisfies_child_contract_capabilities_missing_disjunct_returns_false() {
        // The context only provides `sw.os`; the disjunction over
        // `arch.sw` has no applicable matches so the whole thing
        // fails. `get_not_satisfied_child_requirements` reports
        // exactly one unsatisfied conjunct.
        let mut container = container();
        let ctx = contract(json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {"type": "sw.os", "slug": "debian", "version": "wheezy"}
            ]
        }));
        container.add_child(ctx).unwrap();

        let child = stack_with_requires(json!([
            {"slug": "debian", "type": "sw.os"},
            {
                "or": [
                    {"slug": "amd64", "type": "arch.sw"},
                    {"slug": "i386", "type": "arch.sw"}
                ]
            }
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
        assert_eq!(
            container
                .get_not_satisfied_child_requirements(&child, None)
                .len(),
            1
        );
    }

    #[test]
    fn satisfies_child_contract_composite_one_unfulfilled_returns_false() {
        let mut container = container();
        let composite = contract(json!({
            "type": "meta.composite",
            "slug": "test",
            "children": {
                "sw.os": {"type": "sw.os", "slug": "debian", "version": "wheezy"},
                "arch.sw": {"type": "arch.sw", "slug": "amd64", "version": "1"}
            }
        }));
        container.add_child(composite).unwrap();

        let child = stack_with_requires(json!([
            {"slug": "fedora", "type": "sw.os"},
            {
                "or": [
                    {"slug": "amd64", "type": "arch.sw"},
                    {"slug": "i386", "type": "arch.sw"}
                ]
            }
        ]));
        assert!(!container.satisfies_child_contract(&child, None));
    }

    #[test]
    fn satisfies_child_contract_composite_unfulfilled_ignored_by_types_filter() {
        // The unfulfilled `sw.os` requirement is outside the type
        // filter, so only the fulfilled `arch.sw` disjunction counts.
        let mut container = container();
        let composite = contract(json!({
            "type": "meta.composite",
            "slug": "test",
            "children": {
                "sw.os": {"type": "sw.os", "slug": "debian", "version": "wheezy"},
                "arch.sw": {"type": "arch.sw", "slug": "amd64", "version": "1"}
            }
        }));
        container.add_child(composite).unwrap();

        let child = stack_with_requires(json!([
            {"slug": "fedora", "type": "sw.os"},
            {
                "or": [
                    {"slug": "amd64", "type": "arch.sw"},
                    {"slug": "i386", "type": "arch.sw"}
                ]
            }
        ]));
        let allowed: &[&str] = &["arch.sw"];
        assert!(container.satisfies_child_contract(&child, Some(allowed)));
    }

    #[test]
    fn satisfies_child_contract_fulfilled_composite_argument() {
        // `satisfies_child_contract` walks the argument's descendants
        // for compiled requirements. A composite child whose
        // grandchildren require `arch.sw amd64` is satisfied when
        // the container has `arch.sw amd64` as a direct child.
        let mut container = container();
        let arch = contract(json!({
            "type": "arch.sw",
            "slug": "amd64"
        }));
        container.add_child(arch).unwrap();

        let composite = contract(json!({
            "type": "meta.composite",
            "slug": "test",
            "children": {
                "sw.os": {
                    "type": "sw.os",
                    "slug": "debian",
                    "version": "wheezy",
                    "requires": [{"type": "arch.sw", "slug": "amd64"}]
                }
            }
        }));
        assert!(container.satisfies_child_contract(&composite, None));
    }

    #[test]
    fn satisfies_child_contract_unfulfilled_composite_argument() {
        let mut container = container();
        let arch = contract(json!({
            "type": "arch.sw",
            "slug": "amd64"
        }));
        container.add_child(arch).unwrap();

        let composite = contract(json!({
            "type": "meta.composite",
            "slug": "test",
            "children": {
                "sw.os": {
                    "type": "sw.os",
                    "slug": "debian",
                    "version": "wheezy",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                }
            }
        }));
        assert!(!container.satisfies_child_contract(&composite, None));
    }

    // are_children_satisfied

    #[test]
    fn are_children_satisfied_returns_true_for_satisfied_context() {
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "name": "Debian",
                    "slug": "debian",
                    "requires": [
                        {
                            "or": [
                                {"type": "hw.device-type", "slug": "artik10"},
                                {"type": "hw.device-type", "slug": "raspberry-pi"}
                            ]
                        }
                    ]
                })),
                contract(json!({
                    "type": "hw.device-type",
                    "slug": "artik10",
                    "name": "Samsung Artik 10",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                })),
                contract(json!({
                    "type": "arch.sw",
                    "slug": "armv7hf",
                    "name": "armv7hf"
                })),
            ])
            .unwrap();
        assert!(container.are_children_satisfied(None));
    }

    #[test]
    fn are_children_satisfied_returns_false_for_unsatisfied_context() {
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "name": "Debian",
                    "slug": "debian",
                    "requires": [
                        {
                            "or": [
                                {"type": "hw.device-type", "slug": "artik10"},
                                {"type": "hw.device-type", "slug": "raspberry-pi"}
                            ]
                        }
                    ]
                })),
                contract(json!({
                    "type": "hw.device-type",
                    "slug": "artik10",
                    "name": "Samsung Artik 10",
                    "requires": [{"type": "arch.sw", "slug": "amd64"}]
                })),
                contract(json!({
                    "type": "arch.sw",
                    "slug": "armv7hf",
                    "name": "armv7hf"
                })),
            ])
            .unwrap();
        assert!(!container.are_children_satisfied(None));
    }

    #[test]
    fn are_children_satisfied_returns_false_for_missing_requirement() {
        let mut container = container();
        container
            .add_children(vec![contract(json!({
                "type": "sw.os",
                "name": "Debian",
                "slug": "debian",
                "requires": [{"type": "hw.device-type", "slug": "artik10"}]
            }))])
            .unwrap();
        assert!(!container.are_children_satisfied(None));
    }

    #[test]
    fn are_children_satisfied_skips_disjoint_types() {
        // The child requires `hw.device-type` but the filter only
        // cares about `arch.sw` — the child's requirement types are
        // disjoint with the filter, so the child is skipped and the
        // overall check is trivially satisfied.
        let mut container = container();
        container
            .add_children(vec![contract(json!({
                "type": "sw.os",
                "name": "Debian",
                "slug": "debian",
                "requires": [{"type": "hw.device-type", "slug": "artik10"}]
            }))])
            .unwrap();
        let allowed: &[&str] = &["arch.sw"];
        assert!(container.are_children_satisfied(Some(allowed)));
    }

    #[test]
    fn are_children_satisfied_types_filter_satisfied_subset() {
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "name": "Debian",
                    "slug": "debian",
                    "requires": [
                        {
                            "or": [
                                {"type": "hw.device-type", "slug": "artik10"},
                                {"type": "hw.device-type", "slug": "raspberry-pi"}
                            ]
                        }
                    ]
                })),
                contract(json!({
                    "type": "hw.device-type",
                    "slug": "artik10",
                    "name": "Samsung Artik 10",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                })),
                contract(json!({
                    "type": "arch.sw",
                    "slug": "armv7hf",
                    "name": "armv7hf"
                })),
            ])
            .unwrap();
        let allowed: &[&str] = &["hw.device-type"];
        assert!(container.are_children_satisfied(Some(allowed)));
    }

    #[test]
    fn are_children_satisfied_types_filter_satisfied_in_unsatisfied_context() {
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "name": "Debian",
                    "slug": "debian",
                    "requires": [
                        {
                            "or": [
                                {"type": "hw.device-type", "slug": "intel-edison"},
                                {"type": "hw.device-type", "slug": "raspberry-pi"}
                            ]
                        }
                    ]
                })),
                contract(json!({
                    "type": "hw.device-type",
                    "slug": "artik10",
                    "name": "Samsung Artik 10",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                })),
                contract(json!({
                    "type": "arch.sw",
                    "slug": "armv7hf",
                    "name": "armv7hf"
                })),
            ])
            .unwrap();
        let allowed: &[&str] = &["arch.sw"];
        assert!(container.are_children_satisfied(Some(allowed)));
    }

    #[test]
    fn are_children_satisfied_unknown_type_filter_in_unsatisfied_context() {
        // No child references `foo` in its requirements, so the
        // filter is disjoint for every child and the whole check is
        // trivially satisfied.
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "name": "Debian",
                    "slug": "debian",
                    "requires": [
                        {
                            "or": [
                                {"type": "hw.device-type", "slug": "intel-edison"},
                                {"type": "hw.device-type", "slug": "raspberry-pi"}
                            ]
                        }
                    ]
                })),
                contract(json!({
                    "type": "hw.device-type",
                    "slug": "artik10",
                    "name": "Samsung Artik 10",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                })),
                contract(json!({
                    "type": "arch.sw",
                    "slug": "armv7hf",
                    "name": "armv7hf"
                })),
            ])
            .unwrap();
        let allowed: &[&str] = &["foo"];
        assert!(container.are_children_satisfied(Some(allowed)));
    }

    #[test]
    fn are_children_satisfied_types_filter_unsatisfied_returns_false() {
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "name": "Debian",
                    "slug": "debian",
                    "requires": [
                        {
                            "or": [
                                {"type": "hw.device-type", "slug": "intel-edison"},
                                {"type": "hw.device-type", "slug": "raspberry-pi"}
                            ]
                        }
                    ]
                })),
                contract(json!({
                    "type": "hw.device-type",
                    "slug": "artik10",
                    "name": "Samsung Artik 10",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                })),
                contract(json!({
                    "type": "arch.sw",
                    "slug": "armv7hf",
                    "name": "armv7hf"
                })),
            ])
            .unwrap();
        let allowed: &[&str] = &["hw.device-type"];
        assert!(!container.are_children_satisfied(Some(allowed)));
    }

    #[test]
    fn are_children_satisfied_mixed_filter_returns_false_when_one_type_unsatisfied() {
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "name": "Debian",
                    "slug": "debian",
                    "requires": [
                        {
                            "or": [
                                {"type": "hw.device-type", "slug": "intel-edison"},
                                {"type": "hw.device-type", "slug": "raspberry-pi"}
                            ]
                        }
                    ]
                })),
                contract(json!({
                    "type": "hw.device-type",
                    "slug": "artik10",
                    "name": "Samsung Artik 10",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                })),
                contract(json!({
                    "type": "arch.sw",
                    "slug": "armv7hf",
                    "name": "armv7hf"
                })),
            ])
            .unwrap();
        let allowed: &[&str] = &["arch.sw", "hw.device-type"];
        assert!(!container.are_children_satisfied(Some(allowed)));
    }

    #[test]
    fn are_children_satisfied_two_satisfied_types_returns_true() {
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "name": "Debian",
                    "slug": "debian",
                    "requires": [
                        {
                            "or": [
                                {"type": "hw.device-type", "slug": "artik10"},
                                {"type": "hw.device-type", "slug": "raspberry-pi"}
                            ]
                        }
                    ]
                })),
                contract(json!({
                    "type": "hw.device-type",
                    "slug": "artik10",
                    "name": "Samsung Artik 10",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                })),
                contract(json!({
                    "type": "arch.sw",
                    "slug": "armv7hf",
                    "name": "armv7hf"
                })),
            ])
            .unwrap();
        let allowed: &[&str] = &["arch.sw", "hw.device-type"];
        assert!(container.are_children_satisfied(Some(allowed)));
    }

    #[test]
    fn are_children_satisfied_nested_contexts_all_satisfied() {
        // A container with three `child` contracts, each wrapping a
        // sub-contract — the recursive `get_children` walk must
        // discover the nested requirements across sibling subtrees.
        let container = contract(json!({
            "type": "foo",
            "slug": "bar",
            "children": {
                "child": {
                    "child-1": {
                        "type": "child",
                        "slug": "child-1",
                        "children": {
                            "sw.os": {
                                "type": "sw.os",
                                "name": "Debian",
                                "slug": "debian",
                                "requires": [
                                    {"type": "hw.device-type", "slug": "artik10"}
                                ]
                            }
                        }
                    },
                    "child-2": {
                        "type": "child",
                        "slug": "child-2",
                        "children": {
                            "hw.device-type": {
                                "type": "hw.device-type",
                                "slug": "artik10",
                                "name": "Samsung Artik 10",
                                "requires": [
                                    {"type": "arch.sw", "slug": "armv7hf"}
                                ]
                            }
                        }
                    },
                    "child-3": {
                        "type": "child",
                        "slug": "child-3",
                        "children": {
                            "arch.sw": {
                                "type": "arch.sw",
                                "slug": "armv7hf",
                                "name": "armv7hf"
                            }
                        }
                    }
                }
            }
        }));
        let container = container;
        assert!(container.are_children_satisfied(None));
    }

    #[test]
    fn are_children_satisfied_nested_contexts_unsatisfied() {
        let container = contract(json!({
            "type": "foo",
            "slug": "bar",
            "children": {
                "child": {
                    "child-1": {
                        "type": "child",
                        "slug": "child-1",
                        "children": {
                            "sw.os": {
                                "type": "sw.os",
                                "name": "Debian",
                                "slug": "debian",
                                "requires": [
                                    {"type": "hw.device-type", "slug": "artik10"}
                                ]
                            }
                        }
                    },
                    "child-2": {
                        "type": "child",
                        "slug": "child-2",
                        "children": {
                            "hw.device-type": {
                                "type": "hw.device-type",
                                "slug": "artik10",
                                "name": "Samsung Artik 10",
                                "requires": [
                                    {"type": "arch.sw", "slug": "armv7hf"}
                                ]
                            }
                        }
                    },
                    "child-3": {
                        "type": "child",
                        "slug": "child-3",
                        "children": {
                            "arch.sw": {
                                "type": "arch.sw",
                                "slug": "armel",
                                "name": "armel"
                            }
                        }
                    }
                }
            }
        }));
        assert!(!container.are_children_satisfied(None));
    }

    // get_not_satisfied_child_requirements

    #[test]
    fn get_not_satisfied_empty_when_no_requirements() {
        let container = container();
        let child = contract(json!({
            "type": "test",
            "slug": "foo",
            "version": "1.0.0"
        }));
        let out = container.get_not_satisfied_child_requirements(&child, None);
        assert!(out.is_empty());
    }

    #[test]
    fn get_not_satisfied_reports_single_unfulfilled_match() {
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "void", "type": "sw.os"}
        ]));
        let out = container.get_not_satisfied_child_requirements(&child, None);
        assert_eq!(out.len(), 1);
        match &out[0] {
            Requirement::Match(m) => {
                assert_eq!(m.kind.as_str(), "sw.os");
                assert_eq!(m.slug.as_ref().unwrap().as_str(), "void");
            }
            other => panic!("expected Match, got {other:?}"),
        }
    }

    #[test]
    fn get_not_satisfied_reports_all_unfulfilled_conjuncts() {
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "void", "type": "sw.os"},
            {"slug": "missing", "type": "hw.device-type"}
        ]));
        let out = container.get_not_satisfied_child_requirements(&child, None);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn get_not_satisfied_empty_for_fulfilled_child() {
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        let child = stack_with_requires(json!([
            {"slug": "debian", "type": "sw.os", "version": "wheezy"}
        ]));
        let out = container.get_not_satisfied_child_requirements(&child, None);
        assert!(out.is_empty());
    }

    // get_all_not_satisfied_child_requirements

    #[test]
    fn get_all_not_satisfied_empty_when_everything_satisfied() {
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "slug": "debian",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                })),
                contract(json!({
                    "type": "arch.sw",
                    "slug": "armv7hf"
                })),
            ])
            .unwrap();
        let out = container.get_all_not_satisfied_child_requirements(None);
        assert!(out.is_empty());
    }

    #[test]
    fn get_all_not_satisfied_reports_missing_requirements() {
        let mut container = container();
        container
            .add_children(vec![contract(json!({
                "type": "sw.os",
                "slug": "debian",
                "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
            }))])
            .unwrap();
        let out = container.get_all_not_satisfied_child_requirements(None);
        assert_eq!(out.len(), 1);
        match &out[0] {
            Requirement::Match(m) => {
                assert_eq!(m.kind.as_str(), "arch.sw");
                assert_eq!(m.slug.as_ref().unwrap().as_str(), "armv7hf");
            }
            other => panic!("expected Match, got {other:?}"),
        }
    }

    #[test]
    fn get_all_not_satisfied_disjoint_filter_reports_own_compiled_requirements() {
        // The child's own compiled requirements target `arch.sw`,
        // but the filter only allows `hw.device-type`. The disjoint
        // branch reports the child's own compiled requirements
        // wholesale because they can't possibly be satisfied within
        // the current scope.
        let mut container = container();
        container
            .add_children(vec![contract(json!({
                "type": "sw.os",
                "slug": "debian",
                "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
            }))])
            .unwrap();
        let allowed: &[&str] = &["hw.device-type"];
        let out = container.get_all_not_satisfied_child_requirements(Some(allowed));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn get_all_not_satisfied_empty_when_child_has_no_requirements() {
        let mut container = container();
        container
            .add_children(vec![sw_os("debian", "wheezy")])
            .unwrap();
        let out = container.get_all_not_satisfied_child_requirements(None);
        assert!(out.is_empty());
    }

    #[test]
    fn get_all_not_satisfied_mixed_disjoint_and_normal_children() {
        // Two descendants with different requirement types. The filter
        // matches one (`arch.sw`) and misses the other
        // (`hw.device-type` is disjoint from the `arch.sw` filter).
        // Both branches of the per-descendant loop must execute in one
        // call and their outputs concatenated into a single vector:
        //
        // - disjoint child → reports its own compiled requirement
        //   wholesale (the `hw.device-type` match)
        // - non-disjoint child → evaluated normally; reports its
        //   single unsatisfied `arch.sw` match because no child of
        //   that type exists in the container
        let mut container = container();
        container
            .add_children(vec![
                contract(json!({
                    "type": "sw.os",
                    "slug": "debian",
                    "requires": [{"type": "arch.sw", "slug": "armv7hf"}]
                })),
                contract(json!({
                    "type": "sw.stack",
                    "slug": "nodejs",
                    "requires": [{"type": "hw.device-type", "slug": "artik10"}]
                })),
            ])
            .unwrap();
        let allowed: &[&str] = &["arch.sw"];
        let out = container.get_all_not_satisfied_child_requirements(Some(allowed));
        assert_eq!(out.len(), 2);
        let kinds: HashSet<&str> = out
            .iter()
            .map(|r| match r {
                Requirement::Match(m) => m.kind.as_str(),
                other => panic!("expected Match, got {other:?}"),
            })
            .collect();
        assert!(kinds.contains("arch.sw"));
        assert!(kinds.contains("hw.device-type"));
    }

    #[test]
    fn are_children_satisfied_with_none_filter_does_not_disjoint_skip() {
        // Pin the invariant that passing `None` for `types`
        // evaluates every descendant's requirements regardless of
        // the descendant's requirement-types set. The single
        // descendant references an unknown type; without a filter,
        // the requirement must be checked and found unsatisfied.
        let mut container = container();
        container
            .add_children(vec![contract(json!({
                "type": "sw.os",
                "slug": "debian",
                "requires": [{"type": "hw.device-type", "slug": "artik10"}]
            }))])
            .unwrap();
        assert!(!container.are_children_satisfied(None));
    }

    #[test]
    fn are_children_satisfied_cross_subtree_with_types_filter() {
        // Pins the invariant that `root_children` in
        // `check_descendants_satisfied_recursive` is the full
        // recursive search scope — so a deeply nested descendant in
        // one subtree can satisfy another subtree's requirement
        // even with a non-trivial `types` filter applied.
        //
        // Tree:
        //   container
        //   ├─ group-1 (type=group)
        //   │    └─ sw.os debian requires {hw.device-type artik10}
        //   └─ group-2 (type=group)
        //        └─ sub (type=subgroup)
        //             └─ hw.device-type artik10  (satisfies group-1's grandchild)
        //
        // With types=["hw.device-type"]:
        // - `group-1` has no direct requirement types → disjoint → skip,
        //    recurse into its subtree
        //    - `sw.os debian` has direct requirement type `hw.device-type`
        //      → not disjoint → evaluate, and the check must find
        //      `artik10` two subtrees and two levels away
        // - `group-2` similarly disjoint → skip, recurse
        //    - `sub` disjoint → skip, recurse
        //      - `hw.device-type artik10` has no requires → trivially
        //        satisfied
        //
        // If `root_children` were ever scoped to the current walk
        // level, the cross-subtree lookup would fail. This test
        // locks in the cross-subtree visibility.
        let container = contract(json!({
            "type": "foo",
            "slug": "bar",
            "children": {
                "group": {
                    "group-1": {
                        "type": "group",
                        "slug": "group-1",
                        "children": {
                            "sw.os": {
                                "type": "sw.os",
                                "slug": "debian",
                                "requires": [
                                    {"type": "hw.device-type", "slug": "artik10"}
                                ]
                            }
                        }
                    },
                    "group-2": {
                        "type": "group",
                        "slug": "group-2",
                        "children": {
                            "subgroup": {
                                "type": "subgroup",
                                "slug": "sub",
                                "children": {
                                    "hw.device-type": {
                                        "type": "hw.device-type",
                                        "slug": "artik10"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }));
        let allowed: &[&str] = &["hw.device-type"];
        assert!(container.are_children_satisfied(Some(allowed)));
    }
}
