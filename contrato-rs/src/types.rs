//! Core types for the contrato contract system.
//!
//! Defines the data structures used to represent contracts, matchers,
//! requirements, and assets. All types implement serde Serialize/Deserialize
//! for JSON round-trip fidelity.

use std::collections::HashMap;
use std::fmt;

use serde::de;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::children_tree::ChildrenTree;
use crate::error::JsonError;
use crate::template;

/// Type constant for universe contracts (collection of all available contracts).
pub const UNIVERSE: &str = "meta.universe";

/// Error returned when a string is not a valid [`Kind`] or [`Slug`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidIdentifier {
    /// The input was empty.
    Empty,
    /// The first character was not an ASCII letter.
    Start(String),
    /// A character outside the accepted set was found.
    Character(String, char),
    /// A dotted path segment was empty (trailing or consecutive dots).
    EmptySegment(String),
}

impl fmt::Display for InvalidIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InvalidIdentifier::Empty => write!(f, "cannot be empty"),
            InvalidIdentifier::Start(s) => write!(f, "'{s}' must start with a letter"),
            InvalidIdentifier::Character(s, c) => {
                write!(f, "'{s}' contains an invalid character '{c}'")
            }
            InvalidIdentifier::EmptySegment(s) => write!(f, "'{s}' contains an empty segment"),
        }
    }
}

impl std::error::Error for InvalidIdentifier {}

/// Checks a string as an ASCII letter followed by ASCII letters, digits or one
/// of `extra`.
///
/// With `digit_start`, the first character may also be an ASCII digit; any
/// other first character is then reported as an invalid character.
fn check_pattern(s: &str, extra: &[char], digit_start: bool) -> Result<(), InvalidIdentifier> {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return Err(InvalidIdentifier::Empty);
    };
    if digit_start {
        if !first.is_ascii_alphanumeric() {
            return Err(InvalidIdentifier::Character(s.to_owned(), first));
        }
    } else if !first.is_ascii_alphabetic() {
        return Err(InvalidIdentifier::Start(s.to_owned()));
    }
    for c in chars {
        if !c.is_ascii_alphanumeric() && !extra.contains(&c) {
            return Err(InvalidIdentifier::Character(s.to_owned(), c));
        }
    }
    Ok(())
}

/// Validates a contract type
///
/// The type must have the format `^[a-zA-Z][a-zA-Z0-9.-]*$` and be a valid
/// [`crate::path::DottedPath`], i.e. it should have no empty segments.
///
/// A value carrying a `{{...}}` template expression is deferred whole: its
/// final form is only known once the contract is interpolated.
pub(crate) fn validate_kind(s: &str) -> Result<(), InvalidIdentifier> {
    if let Err(e) = check_pattern(s, &['-', '.'], false) {
        if template::has_template(s) {
            return Ok(());
        }
        return Err(e);
    }
    if s.ends_with('.') || s.contains("..") {
        return Err(InvalidIdentifier::EmptySegment(s.to_owned()));
    }
    Ok(())
}

/// Validates a slug
///
/// The slug must have the format `^[a-zA-Z0-9][a-zA-Z0-9.-+]*$`. Unlike a
/// type, it may start with a digit, as in `243390-rpi3`.
///
/// Template expressions are deferred as in [`validate_kind`].
pub(crate) fn validate_slug(s: &str) -> Result<(), InvalidIdentifier> {
    match check_pattern(s, &['-', '.', '+'], true) {
        Err(_) if template::has_template(s) => Ok(()),
        result => result,
    }
}

/// A contract type/kind string (e.g., `sw.os`, `hw.device-type`).
///
/// Type strings identify the category of the *thing* a contract describes,
/// using dot-separated namespacing.
///
/// ```rust
/// use contrato::Kind;
///
/// let kind = Kind::from("hw.device-type");
/// assert_eq!(kind.as_str(), "hw.device-type");
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Kind(String);

impl Kind {
    /// Creates a new contract type from a string.
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// Returns the type as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Kind {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl From<String> for Kind {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

/// A contract slug identifier (e.g., `debian`, `raspberry-pi`).
///
/// Slugs identify a contract within its type.
///
/// ```rust
/// use contrato::Slug;
///
/// let slug = Slug::from("raspberry-pi");
/// assert_eq!(slug.to_string(), "raspberry-pi");
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Slug(String);

impl Slug {
    /// Creates a new slug from a string.
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// Returns the slug as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Slug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for Slug {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl From<String> for Slug {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

/// Deserializes and validates a contract type field.
fn deserialize_kind<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Kind, D::Error> {
    let kind = Kind::deserialize(deserializer)?;
    validate_kind(kind.as_str())
        .map_err(|e| de::Error::custom(format!("invalid contract type: {e}")))?;
    Ok(kind)
}

/// Deserializes and validates an optional slug field.
fn deserialize_slug<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Slug>, D::Error> {
    let slug = Option::<Slug>::deserialize(deserializer)?;
    if let Some(slug) = &slug {
        validate_slug(slug.as_str())
            .map_err(|e| de::Error::custom(format!("invalid slug: {e}")))?;
    }
    Ok(slug)
}

/// Deserializes and validates a list of slugs (contract aliases).
fn deserialize_slug_list<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Slug>, D::Error> {
    let slugs = Vec::<Slug>::deserialize(deserializer)?;
    for slug in &slugs {
        validate_slug(slug.as_str())
            .map_err(|e| de::Error::custom(format!("invalid alias: {e}")))?;
    }
    Ok(slugs)
}

/// Error returned when a string is not valid semver.
///
/// Produced by [`Version::semver`] and [`VersionReq::semver`], the
/// constructors that refuse the identifier fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidSemver {
    /// The string is not a semver version, even after padding partial
    /// versions such as `2.31` to `2.31.0`.
    Version(String),
    /// The string is not a semver range.
    Range(String),
}

impl fmt::Display for InvalidSemver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            InvalidSemver::Version(s) => write!(f, "'{s}' is not a valid semver version"),
            InvalidSemver::Range(s) => write!(f, "'{s}' is not a valid semver range"),
        }
    }
}

impl std::error::Error for InvalidSemver {}

/// Internal representation of a version: either valid semver or a plain
/// identifier (e.g., `wheezy`, `jessie`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum VersionInner {
    /// Full three-component semver parsed directly (e.g. `"1.2.3"`).
    Semver(semver::Version),
    /// Partial semver padded with `.0` components (e.g. `"2.31"` ->
    /// `"2.31.0"`). The original string is kept for serialization.
    PartialSemver {
        parsed: semver::Version,
        original: String,
    },
    Identifier(String),
}

/// A contract version (e.g., `1.0.0`, `2.31`, `wheezy`).
///
/// Partial versions such as `"2.31"` are treated as semver (`2.31.0`) so
/// they take part in range comparisons, while serializing back to the
/// string they were written with. Anything that is not semver-shaped is
/// kept as a plain identifier and compared for equality.
///
/// ```rust
/// use contrato::Version;
///
/// let partial = Version::new("2.31");
/// assert!(partial.is_semver());
/// assert_eq!(partial.to_string(), "2.31");
///
/// let identifier = Version::new("wheezy");
/// assert!(!identifier.is_semver());
/// ```
///
/// Use [`Version::semver`] when the value is meant to be a version
/// rather than an identifier, so a typo fails instead of silently
/// becoming one:
///
/// ```rust
/// use contrato::Version;
///
/// assert!(Version::semver("2.31").is_ok());
/// assert!(Version::semver("wheezy").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Version(VersionInner);

impl Version {
    /// Creates a new version by parsing the string.
    pub fn new(s: impl Into<String>) -> Self {
        let s = s.into();
        if let Ok(v) = semver::Version::parse(&s) {
            return Self(VersionInner::Semver(v));
        }
        // Pad partial versions: "2.31" -> "2.31.0", "1" -> "1.0.0"
        let dot_count = s.chars().filter(|&c| c == '.').count();
        let padded = match dot_count {
            0 => format!("{s}.0.0"),
            1 => format!("{s}.0"),
            _ => return Self(VersionInner::Identifier(s)),
        };
        match semver::Version::parse(&padded) {
            Ok(parsed) => Self(VersionInner::PartialSemver {
                parsed,
                original: s,
            }),
            Err(_) => Self(VersionInner::Identifier(s)),
        }
    }

    /// Creates a new version, failing if the string is not semver.
    ///
    /// Partial versions are accepted and padded exactly as
    /// [`Version::new`] does; only values that would fall back to an
    /// identifier are rejected.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidSemver::Version`] if the string does not parse
    /// as a semver version.
    ///
    /// ```rust
    /// use contrato::Version;
    ///
    /// assert_eq!(Version::semver("2.31")?.to_string(), "2.31");
    ///
    /// let err = Version::semver("wheezy").unwrap_err();
    /// assert_eq!(err.to_string(), "'wheezy' is not a valid semver version");
    /// # Ok::<(), contrato::InvalidSemver>(())
    /// ```
    pub fn semver(s: impl Into<String>) -> Result<Self, InvalidSemver> {
        match Self::new(s) {
            Self(VersionInner::Identifier(s)) => Err(InvalidSemver::Version(s)),
            v => Ok(v),
        }
    }

    /// Returns `true` if this version was parsed as semver (including
    /// partial versions that were padded).
    pub fn is_semver(&self) -> bool {
        matches!(
            self.0,
            VersionInner::Semver(_) | VersionInner::PartialSemver { .. }
        )
    }

    /// Returns the parsed semver value, if any.
    fn as_semver(&self) -> Option<&semver::Version> {
        match &self.0 {
            VersionInner::Semver(v) | VersionInner::PartialSemver { parsed: v, .. } => Some(v),
            VersionInner::Identifier(_) => None,
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            VersionInner::Semver(v) => write!(f, "{v}"),
            VersionInner::PartialSemver { original, .. } => f.write_str(original),
            VersionInner::Identifier(s) => f.write_str(s),
        }
    }
}

impl Serialize for Version {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Version::new(s))
    }
}

/// Internal representation of a version requirement: either a valid semver
/// range or a plain identifier used for exact equality matching.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum VersionReqInner {
    SemverRange(semver::VersionReq),
    Identifier(String),
}

/// A version requirement or range (e.g., `>=1.0.0`, `^2.3`, `wheezy`).
///
/// A string that parses as a semver range is matched as a range; anything
/// else is kept as an identifier and matched by exact equality.
///
/// ```rust
/// use contrato::{Version, VersionReq};
///
/// let range = VersionReq::from(">=2.17");
/// assert!(range.matches(&Version::new("2.31")));
/// assert!(!range.matches(&Version::new("2.10")));
///
/// let identifier = VersionReq::from("wheezy");
/// assert!(identifier.matches(&Version::new("wheezy")));
/// ```
///
/// Use [`VersionReq::semver`] when the value is meant to be a range
/// rather than an identifier, so a typo fails instead of silently
/// becoming one:
///
/// ```rust
/// use contrato::VersionReq;
///
/// assert!(VersionReq::semver(">=2.17").is_ok());
/// assert!(VersionReq::semver(">>=2.17").is_err());
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VersionReq(VersionReqInner);

impl VersionReq {
    /// Creates a new version requirement by parsing the string.
    pub fn new(s: impl Into<String>) -> Self {
        let s = s.into();
        match semver::VersionReq::parse(&s) {
            Ok(r) => Self(VersionReqInner::SemverRange(r)),
            Err(_) => Self(VersionReqInner::Identifier(s)),
        }
    }

    /// Creates a new version requirement, failing if the string is not
    /// a semver range.
    ///
    /// # Errors
    ///
    /// Returns [`InvalidSemver::Range`] if the string does not parse as
    /// a semver range.
    ///
    /// ```rust
    /// use contrato::{Version, VersionReq};
    ///
    /// let range = VersionReq::semver(">=2.17")?;
    /// assert!(range.matches(&Version::new("2.31")));
    ///
    /// let err = VersionReq::semver("wheezy").unwrap_err();
    /// assert_eq!(err.to_string(), "'wheezy' is not a valid semver range");
    /// # Ok::<(), contrato::InvalidSemver>(())
    /// ```
    pub fn semver(s: impl Into<String>) -> Result<Self, InvalidSemver> {
        let s = s.into();
        match semver::VersionReq::parse(&s) {
            Ok(r) => Ok(Self(VersionReqInner::SemverRange(r))),
            Err(_) => Err(InvalidSemver::Range(s)),
        }
    }

    /// Returns `true` if this was parsed as a valid semver range.
    pub fn is_semver_range(&self) -> bool {
        matches!(self.0, VersionReqInner::SemverRange(_))
    }

    /// Returns `true` if `target` satisfies this requirement.
    ///
    /// A semver range is satisfied by any version inside it; an
    /// identifier requirement is satisfied only by the identical
    /// version string.
    pub fn matches(&self, target: &Version) -> bool {
        // Fast path: both sides are semver (including padded partial versions).
        if let (Some(v), VersionReqInner::SemverRange(r)) = (target.as_semver(), &self.0) {
            return r.matches(v);
        }
        // Fast path: both sides are plain identifiers.
        if let (VersionInner::Identifier(tv), VersionReqInner::Identifier(rv)) =
            (&target.0, &self.0)
        {
            return tv == rv;
        }
        // Mismatched cases: fall back to string comparison.
        target.to_string() == self.to_string()
    }
}

impl fmt::Display for VersionReq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            VersionReqInner::SemverRange(r) => write!(f, "{r}"),
            VersionReqInner::Identifier(s) => f.write_str(s),
        }
    }
}

impl From<&str> for VersionReq {
    fn from(s: &str) -> Self {
        Self::new(s)
    }
}

impl From<String> for VersionReq {
    fn from(s: String) -> Self {
        Self::new(s)
    }
}

impl Serialize for VersionReq {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for VersionReq {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(VersionReq::new(s))
    }
}

/// An asset attached to a contract, with a URL and optional metadata.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Asset {
    /// The URL where the asset can be retrieved.
    pub url: String,

    /// Optional human-readable name for the asset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Optional checksum for integrity verification.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<String>,

    /// Optional checksum algorithm (e.g., `"sha256"`).
    #[serde(rename = "checksumType", skip_serializing_if = "Option::is_none")]
    pub checksum_type: Option<String>,

    /// Additional fields not captured above, preserved for round-trip fidelity.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A matcher that references contracts by type and optional additional criteria.
///
/// Used as requirement targets: what a contract needs from its context. Any
/// criteria outside type, slug and version belong in `data`, not as
/// top-level fields.
///
/// ```rust
/// use contrato::Matcher;
/// use serde_json::json;
///
/// let matcher = Matcher::new("sw.library")
///     .with_slug("glibc")
///     .with_version(">=2.17")
///     .with_data(json!({ "arch": "aarch64" }));
///
/// assert_eq!(matcher.kind.as_str(), "sw.library");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Matcher {
    /// The contract type to match against.
    #[serde(rename = "type")]
    pub kind: Kind,

    /// Optional slug to match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slug: Option<Slug>,

    /// Optional version or semver range to match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<VersionReq>,

    /// Optional structured data for deep matching.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl Matcher {
    /// Creates a new matcher for the given contract type
    ///
    /// Additional criteria can be added via  [`Self::with_slug`],
    /// [`Self::with_version`], and [`Self::with_data`].
    pub fn new(kind: impl Into<Kind>) -> Self {
        Self {
            kind: kind.into(),
            slug: None,
            version: None,
            data: None,
        }
    }

    /// Restricts this matcher to contracts with the given slug.
    pub fn with_slug(mut self, slug: impl Into<Slug>) -> Self {
        self.slug = Some(slug.into());
        self
    }

    /// Restricts this matcher to contracts whose version satisfies
    /// the given requirement.
    ///
    /// Strings are converted as [`VersionReq`] describes: anything that
    /// is not a valid semver range becomes an identifier matched by
    /// exact equality, so a typo silently changes what the matcher
    /// means rather than failing. Pass a [`VersionReq::semver`] instead
    /// of a string to reject a malformed range up front.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use contrato::Matcher;
    ///
    /// // matches any OS contract at v6 or newer
    /// let good = Matcher::new("sw.os").with_version(">=6");
    ///
    /// // typo: matches only a version equal to the string ">>=6"
    /// let bad = Matcher::new("sw.os").with_version(">>=6");
    /// ```
    ///
    /// ```rust
    /// use contrato::{Matcher, VersionReq};
    ///
    /// // the same typo, rejected instead of silently reinterpreted
    /// assert!(VersionReq::semver(">>=6").is_err());
    ///
    /// let matcher = Matcher::new("sw.os").with_version(VersionReq::semver(">=6")?);
    /// # Ok::<(), contrato::InvalidSemver>(())
    /// ```
    pub fn with_version(mut self, version: impl Into<VersionReq>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Restricts this matcher to contracts whose `data` contains every
    /// key in the given payload, with matching values. Nested objects
    /// are compared the same way; extra keys are ignored.
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
}

/// A contract requirement — either a direct match or a boolean operation
/// over a flat list of simple matchers.
///
/// Requirements express what a contract needs:
/// - A simple match: `{"type": "hw.device-type", "slug": "rpi"}`
/// - A disjunction: `{"or": [{"type": "hw.device-type", "slug": "rpi"}, ...]}`
/// - A negation: `{"not": [{"type": "sw.os", "slug": "windows"}]}`
///
/// Only one level of boolean nesting is allowed: the items inside an `or`
/// or a `not` are always simple matchers, so a nested
/// `{"or": [{"or": [...]}]}` shape fails to deserialize.
///
/// ```rust
/// use contrato::Requirement;
/// use serde_json::json;
///
/// let req: Requirement = serde_json::from_value(json!({
///     "or": [
///         { "type": "hw.device-type", "slug": "raspberrypi4-64" },
///         { "type": "hw.device-type", "slug": "raspberrypi5" }
///     ]
/// }))?;
///
/// assert!(matches!(req, Requirement::Or(ref items) if items.len() == 2));
/// # Ok::<(), serde_json::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Requirement {
    /// A direct matcher requirement.
    Match(Matcher),
    /// At least one of the inner matchers must be satisfied.
    Or(Vec<Matcher>),
    /// None of the inner matchers must be satisfied.
    Not(Vec<Matcher>),
}

impl Serialize for Requirement {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Requirement::Match(matcher) => matcher.serialize(serializer),
            Requirement::Or(items) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("or", items)?;
                map.end()
            }
            Requirement::Not(items) => {
                let mut map = serializer.serialize_map(Some(1))?;
                map.serialize_entry("not", items)?;
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for Requirement {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        deserialize_requirement_from_value(value).map_err(de::Error::custom)
    }
}

/// Deserializes a `Requirement` from a `serde_json::Value`.
///
/// Inspects the JSON object for `"or"` or `"not"` keys to determine the
/// variant; the inner items are deserialized as [`Matcher`]s so nested
/// boolean operations fail with a clear serde error. Falls back to
/// `Match` when neither discriminator is present.
fn deserialize_requirement_from_value(value: Value) -> Result<Requirement, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "requirement must be a JSON object".to_string())?;

    if let Some(or_val) = obj.get("or") {
        let items: Vec<Matcher> =
            serde_json::from_value(or_val.clone()).map_err(|e| format!("'or' items: {e}"))?;
        return Ok(Requirement::Or(items));
    }

    if let Some(not_val) = obj.get("not") {
        let items: Vec<Matcher> =
            serde_json::from_value(not_val.clone()).map_err(|e| format!("'not' items: {e}"))?;
        return Ok(Requirement::Not(items));
    }

    let matcher: Matcher = serde_json::from_value(value).map_err(|e| e.to_string())?;
    Ok(Requirement::Match(matcher))
}

/// Contract metadata fields without a type identifier.
///
/// Used for variant definitions that get deep-merged with a base contract
/// during expansion. The `type` in that case comes from the base contract.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PartialContract {
    /// Contract slug.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_slug"
    )]
    pub slug: Option<Slug>,

    /// Semver-compliant version string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<Version>,

    /// Human-readable name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Human-readable description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    /// Alternative slugs for this contract.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_slug_list"
    )]
    pub aliases: Vec<Slug>,

    /// Free-form data specific to the contract type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,

    /// Named assets attached to this contract.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub assets: HashMap<String, Asset>,

    /// Requirements that must be satisfied for this contract.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<Requirement>,

    /// Nested variants (recursive expansion).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<PartialContract>,

    /// Children contracts, nested by type and slug — see [`ChildrenTree`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<ChildrenTree>,
}

/// The raw contract data as deserialized from JSON.
///
/// A full contract has a required `kind` (`type` in JSON), an optional
/// `canonical_slug`, the shared fields of [`PartialContract`], and a
/// catch-all `extra` preserving unknown top-level fields.
///
/// ```rust
/// use contrato::RawContract;
/// use serde_json::json;
///
/// let raw = RawContract::try_from(json!({
///     "type": "sw.library",
///     "slug": "glibc",
///     "version": "2.40"
/// }))?;
///
/// assert_eq!(raw.kind.as_str(), "sw.library");
/// assert_eq!(raw.body.version.map(|v| v.to_string()), Some("2.40".into()));
/// # Ok::<(), contrato::JsonError>(())
/// ```
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RawContract {
    /// The contract type (e.g., `sw.os`, `hw.device-type`).
    #[serde(rename = "type", deserialize_with = "deserialize_kind")]
    pub kind: Kind,

    /// Maps alias slugs back to the canonical slug.
    #[serde(
        rename = "canonicalSlug",
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_slug"
    )]
    pub canonical_slug: Option<Slug>,

    /// Shared contract fields (slug, version, name, data, requires, etc.).
    #[serde(flatten)]
    pub body: PartialContract,

    /// Additional fields not captured above, preserved for round-trip fidelity.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl TryFrom<Value> for RawContract {
    type Error = JsonError;

    /// Reads raw contract data from a JSON [`Value`].
    ///
    /// # Errors
    ///
    /// Returns [`JsonError`] when the value is not a valid contract
    /// document.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use contrato::RawContract;
    /// use serde_json::json;
    ///
    /// let raw = RawContract::try_from(json!({
    ///     "type": "sw.library",
    ///     "slug": "glibc",
    ///     "version": "2.40"
    /// }))?;
    ///
    /// assert_eq!(raw.kind.as_str(), "sw.library");
    /// # Ok::<(), contrato::JsonError>(())
    /// ```
    fn try_from(value: Value) -> Result<Self, Self::Error> {
        serde_json::from_value(value).map_err(JsonError::from)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Deserializes a contract, returning the serde error message on failure.
    fn parse(value: Value) -> Result<RawContract, String> {
        serde_json::from_value::<RawContract>(value).map_err(|e| e.to_string())
    }

    #[test]
    fn raw_contract_try_from_value() {
        let raw = RawContract::try_from(json!({
            "type": "sw.library",
            "slug": "glibc",
            "version": "2.40"
        }))
        .expect("valid raw contract");

        assert_eq!(raw.kind.as_str(), "sw.library");

        let err = RawContract::try_from(json!({ "slug": "glibc" }))
            .expect_err("a contract without a type cannot be deserialized");

        assert!(err.to_string().contains("type"), "{err}");
    }

    #[test]
    fn identifiers_are_plain_wrappers() {
        // Construction never validates: the check belongs to the contract
        // boundary, so hand-built values (matchers, tests) stay cheap.
        assert_eq!(Kind::new("sw os").as_str(), "sw os");
        assert_eq!(Slug::new("1debian").as_str(), "1debian");
        assert_eq!(Kind::default().as_str(), "");
    }

    #[test]
    fn contract_accepts_spec_pattern() {
        for kind in ["sw.os", "hw.device-type", "arch.sw", "meta.universe", "s"] {
            assert!(parse(json!({"type": kind})).is_ok(), "{kind} must be valid");
        }
        // A trailing dot is legal for a slug: slugs are not dotted paths.
        for slug in [
            "debian",
            "raspberry-pi",
            "raspberrypi4-64",
            "node.js",
            "debian.",
            "odroid-u3+",
            "d",
            "243390-rpi3",
            "1debian",
        ] {
            assert!(
                parse(json!({"type": "sw.os", "slug": slug})).is_ok(),
                "{slug} must be valid"
            );
        }
    }

    #[test]
    fn contract_rejects_invalid_type() {
        for kind in ["", "1sw.os", "sw_os", "sw os", "sw.os+arch"] {
            let err = parse(json!({"type": kind})).unwrap_err();
            assert!(err.contains("invalid contract type"), "{kind}: {err}");
        }
    }

    #[test]
    fn contract_rejects_type_that_is_not_a_dotted_path() {
        // Allowed by the pattern alone, rejected because a contract type
        // must also be a valid dotted path.
        for kind in ["sw.os.", "sw..os"] {
            let err = parse(json!({"type": kind})).unwrap_err();
            assert!(err.contains("empty segment"), "{kind}: {err}");
        }
    }

    #[test]
    fn contract_rejects_invalid_slug_fields() {
        let err = parse(json!({"type": "sw.os", "slug": "-debian"})).unwrap_err();
        assert!(err.contains("invalid slug"), "{err}");
        assert!(err.contains("invalid character '-'"), "{err}");

        let err = parse(json!({"type": "sw.os", "canonicalSlug": "Debian Wheezy"})).unwrap_err();
        assert!(err.contains("invalid slug"), "{err}");

        let err = parse(json!({"type": "sw.os", "aliases": ["ok", "no_good"]})).unwrap_err();
        assert!(err.contains("invalid alias"), "{err}");
    }

    #[test]
    fn contract_validates_nested_documents() {
        // Variants deserialize as `PartialContract` and children as nested
        // `RawContract`s, so both carry the same check.
        let err = parse(json!({
            "type": "sw.os",
            "variants": [{"slug": "nodejs_armv7hf"}]
        }))
        .unwrap_err();
        assert!(err.contains("invalid slug"), "{err}");

        let err = parse(json!({
            "type": "sw.os",
            "children": [{"type": "sw os", "slug": "child"}]
        }))
        .unwrap_err();
        assert!(err.contains("invalid contract type"), "{err}");
    }

    #[test]
    fn contract_defers_templated_identifiers() {
        // The final value is only known after interpolation, so template
        // expressions bypass the pattern check.
        assert!(parse(json!({"type": "{{this.data.type}}"})).is_ok());
        assert!(parse(json!({"type": "sw.{{this.data.kind}}"})).is_ok());
        assert!(parse(json!({"type": "sw.os", "slug": "{{this.data.name}}"})).is_ok());
        assert!(parse(json!({"type": "sw.os", "slug": "debian-{{this.version}}"})).is_ok());
    }

    #[test]
    fn matchers_are_not_validated() {
        // Matchers are queries, not documents: they hold whatever the caller
        // asks for, so a typo matches nothing instead of failing to parse.
        let m: Matcher =
            serde_json::from_value(json!({"type": "sw os", "slug": "foo_bar"})).unwrap();
        assert_eq!(m.kind.as_str(), "sw os");
        assert_eq!(m.slug.unwrap().as_str(), "foo_bar");

        let contract = parse(json!({
            "type": "sw.app",
            "requires": [{"type": "sw os"}]
        }));
        assert!(contract.is_ok(), "requirements are matchers, not documents");
    }

    #[test]
    fn deserialize_minimal_contract() {
        let json = json!({
            "type": "arch.sw",
            "name": "armv7hf",
            "slug": "armv7hf"
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.kind.as_str(), "arch.sw");
        assert_eq!(contract.body.slug.as_ref().unwrap().as_str(), "armv7hf");
        assert_eq!(contract.body.name.as_deref(), Some("armv7hf"));
        assert_eq!(contract.body.version, None);
        assert_eq!(contract.body.description, None);
        assert!(contract.body.aliases.is_empty());
        assert_eq!(contract.canonical_slug, None);
        assert_eq!(contract.body.data, None);
        assert!(contract.body.assets.is_empty());
        assert!(contract.body.requires.is_empty());
        assert_eq!(contract.body.children, None);
        assert!(contract.body.variants.is_empty());
        assert!(contract.extra.is_empty());
    }

    #[test]
    fn round_trip_minimal_contract() {
        let input = json!({
            "type": "arch.sw",
            "name": "armv7hf",
            "slug": "armv7hf"
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_contract_with_version() {
        let json = json!({
            "type": "sw.os",
            "name": "Debian Wheezy",
            "version": "wheezy",
            "slug": "debian"
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.kind.as_str(), "sw.os");
        assert_eq!(contract.body.slug.as_ref().unwrap().as_str(), "debian");
        assert_eq!(
            contract.body.version.as_ref().unwrap().to_string(),
            "wheezy"
        );
        assert_eq!(contract.body.name.as_deref(), Some("Debian Wheezy"));
    }

    #[test]
    fn round_trip_contract_with_version() {
        let input = json!({
            "type": "sw.os",
            "name": "Debian Wheezy",
            "version": "wheezy",
            "slug": "debian"
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn version_semver_parsing() {
        let v = Version::new("1.2.3");
        assert!(v.is_semver());
        assert_eq!(v.to_string(), "1.2.3");

        let v = Version::new("wheezy");
        assert!(!v.is_semver());
        assert_eq!(v.to_string(), "wheezy");
    }

    #[test]
    fn version_semver_constructor_rejects_identifiers() {
        assert_eq!(Version::semver("1.2.3").unwrap(), Version::new("1.2.3"));
        // partial versions are still accepted and keep their original form
        assert_eq!(Version::semver("2.31").unwrap().to_string(), "2.31");
        assert_eq!(Version::semver("5").unwrap().to_string(), "5");

        assert_eq!(
            Version::semver("wheezy").unwrap_err(),
            InvalidSemver::Version("wheezy".to_string())
        );
        // use of dots doesn't automatically process the string as a version
        assert_eq!(
            Version::semver("abc.def.1").unwrap_err(),
            InvalidSemver::Version("abc.def.1".to_string())
        );
    }

    #[test]
    fn version_req_semver_constructor_rejects_identifiers() {
        let vr = VersionReq::semver(">=1.0.0").unwrap();
        assert!(vr.is_semver_range());
        assert!(vr.matches(&Version::new("1.2.3")));

        assert_eq!(
            VersionReq::semver("wheezy").unwrap_err(),
            InvalidSemver::Range("wheezy".to_string())
        );
        // a malformed range fails instead of becoming an identifier
        assert_eq!(
            VersionReq::semver(">>=6").unwrap_err(),
            InvalidSemver::Range(">>=6".to_string())
        );
        assert!(!VersionReq::new(">>=6").is_semver_range());
    }

    #[test]
    fn invalid_semver_display_names_the_value() {
        assert_eq!(
            InvalidSemver::Version("wheezy".to_string()).to_string(),
            "'wheezy' is not a valid semver version"
        );
        assert_eq!(
            InvalidSemver::Range(">>=6".to_string()).to_string(),
            "'>>=6' is not a valid semver range"
        );
    }

    #[test]
    fn version_partial_semver_two_components() {
        let v = Version::new("2.31");
        assert!(v.is_semver());
        assert_eq!(v.to_string(), "2.31");
        assert!(VersionReq::new(">=2.17").matches(&v));
        assert!(!VersionReq::new(">=3.0").matches(&v));
    }

    #[test]
    fn version_partial_semver_one_component() {
        let v = Version::new("5");
        assert!(v.is_semver());
        assert_eq!(v.to_string(), "5");
        assert!(VersionReq::new(">=4").matches(&v));
        assert!(!VersionReq::new(">=6").matches(&v));
    }

    #[test]
    fn version_partial_semver_not_a_number() {
        let v = Version::new("abc.def");
        assert!(!v.is_semver());
        assert_eq!(v.to_string(), "abc.def");
    }

    #[test]
    fn version_req_semver_parsing() {
        let vr = VersionReq::new(">=1.0.0");
        assert!(vr.is_semver_range());
        assert_eq!(vr.to_string(), ">=1.0.0");

        let vr = VersionReq::new("wheezy");
        assert!(!vr.is_semver_range());
        assert_eq!(vr.to_string(), "wheezy");
    }

    #[test]
    fn version_req_matches_semver_range_satisfies_semver_version() {
        // Allocation-free fast path: both sides parse as semver, so
        // `matches` dispatches through `semver::VersionReq::matches`
        // on the parsed inner values.
        let target = Version::new("1.2.3");
        assert!(VersionReq::new(">=1.0.0").matches(&target));
        assert!(VersionReq::new("^1.2.0").matches(&target));
        assert!(VersionReq::new("=1.2.3").matches(&target));
    }

    #[test]
    fn version_req_matches_semver_range_rejects_out_of_range() {
        let target = Version::new("0.9.0");
        assert!(!VersionReq::new(">=1.0.0").matches(&target));
    }

    #[test]
    fn version_req_matches_identifier_equality() {
        // Allocation-free fast path: both sides are identifiers, so
        // `matches` compares the stored inner strings directly.
        assert!(VersionReq::new("wheezy").matches(&Version::new("wheezy")));
        assert!(!VersionReq::new("wheezy").matches(&Version::new("jessie")));
    }

    #[test]
    fn version_req_matches_identifier_target_against_semver_range_fallback() {
        // Mismatched case: identifier Version + semver-range
        // VersionReq. The fallback compares `Display` outputs, so
        // "wheezy" is compared against ">=1.0.0" and returns false.
        assert!(!VersionReq::new(">=1.0.0").matches(&Version::new("wheezy")));
    }

    #[test]
    fn version_req_matches_semver_target_against_identifier_req_fallback() {
        // Mismatched case the other way: semver Version + identifier
        // VersionReq. The fallback compares "1.0.0" against the
        // identifier string — they differ.
        assert!(!VersionReq::new("wheezy").matches(&Version::new("1.0.0")));
    }

    #[test]
    fn deserialize_contract_with_simple_requires() {
        let json = json!({
            "type": "sw.stack",
            "slug": "nodejs",
            "requires": [
                {
                    "type": "hw.device-type",
                    "slug": "raspberry-pi"
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.body.requires.len(), 1);
        match &contract.body.requires[0] {
            Requirement::Match(m) => {
                assert_eq!(m.kind.as_str(), "hw.device-type");
                assert_eq!(m.slug.as_ref().unwrap().as_str(), "raspberry-pi");
            }
            _ => panic!("expected Match variant"),
        }
    }

    #[test]
    fn deserialize_contract_rejects_extra_requirement_fields() {
        let json = json!({
            "type": "sw.stack",
            "slug": "nodejs",
            "requires": [
                {
                    "type": "hw.device-type",
                    "slug": "raspberry-pi",
                    "name": "raspberry-pi",
                }
            ]
        });

        let err = serde_json::from_value::<RawContract>(json).unwrap_err();
        assert_eq!(
            err.to_string(),
            "unknown field `name`, expected one of `type`, `slug`, `version`, `data`",
        );
    }

    #[test]
    fn round_trip_contract_with_simple_requires() {
        let input = json!({
            "type": "sw.stack",
            "slug": "nodejs",
            "requires": [
                {
                    "type": "hw.device-type",
                    "slug": "raspberry-pi"
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_requires_with_or_operation() {
        let json = json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [
                {
                    "or": [
                        { "type": "hw.device-type", "slug": "raspberry-pi" },
                        { "type": "hw.device-type", "slug": "raspberry-pi2" }
                    ]
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.body.requires.len(), 1);
        match &contract.body.requires[0] {
            Requirement::Or(items) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].slug.as_ref().unwrap().as_str(), "raspberry-pi");
                assert_eq!(items[1].slug.as_ref().unwrap().as_str(), "raspberry-pi2");
            }
            _ => panic!("expected Or variant"),
        }
    }

    #[test]
    fn round_trip_requires_with_or() {
        let input = json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [
                {
                    "or": [
                        { "type": "hw.device-type", "slug": "raspberry-pi" },
                        { "type": "hw.device-type", "slug": "raspberry-pi2" }
                    ]
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_requires_with_not_operation() {
        let json = json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [
                {
                    "not": [
                        { "type": "sw.os", "slug": "windows" }
                    ]
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.body.requires.len(), 1);
        match &contract.body.requires[0] {
            Requirement::Not(items) => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].slug.as_ref().unwrap().as_str(), "windows");
            }
            _ => panic!("expected Not variant"),
        }
    }

    #[test]
    fn round_trip_requires_with_not() {
        let input = json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [
                {
                    "not": [
                        { "type": "sw.os", "slug": "windows" }
                    ]
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_requires_with_empty_or() {
        let json = json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [{ "or": [] }]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        match &contract.body.requires[0] {
            Requirement::Or(items) => assert!(items.is_empty()),
            _ => panic!("expected Or variant"),
        }
    }

    #[test]
    fn deserialize_requires_with_empty_not() {
        let json = json!({
            "type": "sw.os",
            "slug": "test",
            "requires": [{ "not": [] }]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        match &contract.body.requires[0] {
            Requirement::Not(items) => assert!(items.is_empty()),
            _ => panic!("expected Not variant"),
        }
    }

    #[test]
    fn deserialize_matcher_with_nested_data() {
        let json = json!({
            "type": "arch.sw",
            "slug": "aarch64",
            "requires": [
                {
                    "type": "hw.device-type",
                    "data": { "arch": "aarch64" }
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        match &contract.body.requires[0] {
            Requirement::Match(m) => {
                assert_eq!(m.kind.as_str(), "hw.device-type");
                assert_eq!(m.data.as_ref().unwrap(), &json!({"arch": "aarch64"}));
            }
            _ => panic!("expected Match variant"),
        }
    }

    #[test]
    fn round_trip_matcher_with_nested_data() {
        let input = json!({
            "type": "arch.sw",
            "slug": "aarch64",
            "requires": [
                {
                    "type": "hw.device-type",
                    "data": { "arch": "aarch64" }
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn contract_matcher_equality_is_structural() {
        // Two structurally-identical matchers built independently must
        // compare equal — that is the deduplication invariant the
        // requirements index relies on. Two matchers that differ in any
        // field must not.
        let a = Matcher::new("hw.device-type").with_slug("raspberry-pi");
        let b = Matcher::new("hw.device-type").with_slug("raspberry-pi");
        let c = Matcher::new("hw.device-type").with_slug("raspberry-pi2");
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn contract_matcher_equality_ignores_version_spelling() {
        // Equivalent semver ranges written differently are the same
        // requirement and must deduplicate, the way they did when
        // identity came from the serialized (normalized) form.
        let a = Matcher::new("sw.os").with_version(">=1.0.0");
        let b = Matcher::new("sw.os").with_version(">= 1.0.0");
        assert_eq!(a, b);

        let c = Matcher::new("sw.os").with_version(">=1.0.1");
        assert_ne!(a, c);
    }

    #[test]
    fn contract_matcher_equality_ignores_data_property_order() {
        let a = Matcher::new("hw.device-type").with_data(json!({"arch": "armv7hf", "n": 1}));
        let b = Matcher::new("hw.device-type").with_data(json!({"n": 1, "arch": "armv7hf"}));
        assert_eq!(a, b);
    }

    #[test]
    fn contract_matcher_equality_distinguishes_number_types() {
        // An integer and a float are different JSON values, so matchers
        // carrying them stay distinct.
        let a = Matcher::new("hw.device-type").with_data(json!({"n": 1}));
        let b = Matcher::new("hw.device-type").with_data(json!({"n": 1.0}));
        assert_ne!(a, b);
    }

    /// Hashes a value with the default hasher, for `Hash`/`Eq` consistency
    /// checks.
    fn hash_of<T: std::hash::Hash>(value: &T) -> u64 {
        use std::hash::{DefaultHasher, Hasher};
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn equal_matchers_hash_equally() {
        // The requirements index deduplicates matchers in a hash set, so
        // `Hash` must agree with `Eq` on every field. `Hash` is derived and
        // delegates to `serde_json`'s own impls; this pins the invariant in
        // case anyone reintroduces a hand-written one.
        let pairs = [
            (
                Matcher::new("hw.device-type").with_slug("rpi"),
                Matcher::new("hw.device-type").with_slug("rpi"),
            ),
            (
                Matcher::new("sw.os").with_version(">=1.0.0"),
                Matcher::new("sw.os").with_version(">= 1.0.0"),
            ),
            (
                Matcher::new("sw.os").with_version("wheezy"),
                Matcher::new("sw.os").with_version("wheezy"),
            ),
            (
                Matcher::new("hw.dt").with_data(json!({"a": 1, "b": [1, 2]})),
                Matcher::new("hw.dt").with_data(json!({"b": [1, 2], "a": 1})),
            ),
            (
                Matcher::new("hw.dt").with_data(json!({"nested": {"x": null}})),
                Matcher::new("hw.dt").with_data(json!({"nested": {"x": null}})),
            ),
            (
                Matcher::new("hw.dt").with_data(json!(-1.5)),
                Matcher::new("hw.dt").with_data(json!(-1.5)),
            ),
            (
                // `+0.0 == -0.0`, so they must hash alike. A hand-rolled
                // walk over `f64::to_bits` gets this wrong; `serde_json`
                // special-cases it.
                Matcher::new("hw.dt").with_data(json!({"n": 0.0})),
                Matcher::new("hw.dt").with_data(json!({"n": -0.0})),
            ),
        ];
        for (a, b) in pairs {
            assert_eq!(a, b, "matchers must be equal: {a:?} vs {b:?}");
            assert_eq!(hash_of(&a), hash_of(&b), "equal matchers must hash equally");
        }
    }

    #[test]
    fn equal_requirements_hash_equally() {
        let matcher = Matcher::new("sw.os").with_slug("debian");
        let variants = [
            Requirement::Match(matcher.clone()),
            Requirement::Or(vec![matcher.clone()]),
            Requirement::Not(vec![matcher.clone()]),
        ];
        // Distinct variants over the same matcher must not collide.
        for (i, a) in variants.iter().enumerate() {
            for b in &variants[i + 1..] {
                assert_ne!(hash_of(a), hash_of(b), "{a:?} and {b:?} collided");
            }
        }
    }

    #[test]
    fn contract_requirement_equality_distinguishes_variants() {
        // `Match`, `Or` and `Not` over the same matcher are different
        // requirements and must not collapse in the compiled set.
        let matcher = Matcher::new("sw.os").with_slug("debian");
        let as_match = Requirement::Match(matcher.clone());
        let as_or = Requirement::Or(vec![matcher.clone()]);
        let as_not = Requirement::Not(vec![matcher.clone()]);

        assert_ne!(as_match, as_or);
        assert_ne!(as_or, as_not);
        assert_ne!(as_match, as_not);
        assert_eq!(as_or, Requirement::Or(vec![matcher]));
    }

    #[test]
    fn contract_matcher_serializes_to_canonical_form() {
        // Only the matching criteria appear in serialized output so
        // matchers remain round-trip clean through JSON.
        let m = Matcher::new("hw.device-type").with_slug("raspberry-pi");
        let output = serde_json::to_value(&m).unwrap();
        assert_eq!(
            output,
            json!({"type": "hw.device-type", "slug": "raspberry-pi"})
        );
    }

    #[test]
    fn deserialize_contract_with_children_list() {
        let json = json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {
                    "type": "sw.os",
                    "slug": "debian",
                    "version": "wheezy"
                },
                {
                    "type": "arch.sw",
                    "slug": "amd64",
                    "version": "1"
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        let children = contract.body.children.as_ref().unwrap();
        match children {
            crate::children_tree::ChildrenTree::Multiple(contracts) => {
                assert_eq!(contracts.len(), 2);
                assert_eq!(contracts[0].kind.as_str(), "sw.os");
                assert_eq!(contracts[0].body.slug.as_ref().unwrap().as_str(), "debian");
                assert_eq!(
                    contracts[0].body.version.as_ref().unwrap().to_string(),
                    "wheezy"
                );
                assert_eq!(contracts[1].kind.as_str(), "arch.sw");
            }
            _ => panic!("expected Multiple"),
        }
    }

    #[test]
    fn round_trip_contract_with_children_list() {
        let input = json!({
            "type": "meta.context",
            "slug": "test",
            "children": [
                {
                    "type": "sw.os",
                    "slug": "debian",
                    "version": "wheezy"
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_contract_with_aliases() {
        let json = json!({
            "type": "hw.device-type",
            "name": "Raspberry Pi",
            "slug": "raspberrypi",
            "aliases": ["rpi", "raspberry-pi"]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.body.aliases.len(), 2);
        assert_eq!(contract.body.aliases[0].as_str(), "rpi");
        assert_eq!(contract.body.aliases[1].as_str(), "raspberry-pi");
    }

    #[test]
    fn round_trip_contract_with_aliases() {
        let input = json!({
            "type": "hw.device-type",
            "name": "Raspberry Pi",
            "slug": "raspberrypi",
            "aliases": ["rpi", "raspberry-pi"]
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_contract_with_children_tree() {
        let json = json!({
            "type": "meta.context",
            "slug": "test",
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

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert!(contract.body.children.is_some());
        let children = contract.body.children.as_ref().unwrap();
        match children {
            crate::children_tree::ChildrenTree::Branch(map) => {
                assert!(map.contains_key("arch"));
            }
            _ => panic!("expected Branch"),
        }
    }

    #[test]
    fn round_trip_contract_with_children_tree() {
        let input = json!({
            "type": "meta.context",
            "slug": "test",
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

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_contract_with_multi_children_tree() {
        let json = json!({
            "type": "meta.context",
            "slug": "test",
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

        let contract: RawContract = serde_json::from_value(json).unwrap();
        let children = contract.body.children.as_ref().unwrap();
        match children {
            crate::children_tree::ChildrenTree::Branch(root) => match root.get("arch").unwrap() {
                crate::children_tree::ChildrenTree::Branch(arch) => match arch.get("sw").unwrap() {
                    crate::children_tree::ChildrenTree::Branch(sw) => {
                        assert!(sw.contains_key("armv7hf"));
                        assert!(sw.contains_key("armel"));
                    }
                    _ => panic!("expected Branch at sw"),
                },
                _ => panic!("expected Branch at arch"),
            },
            _ => panic!("expected Branch at root"),
        }
    }

    #[test]
    fn deserialize_contract_with_variants() {
        let json = json!({
            "type": "blob",
            "slug": "nodejs-{{data.arch}}",
            "name": "Node.js",
            "data": { "libc": "musl-libc" },
            "variants": [
                {
                    "data": { "arch": "amd64" },
                    "requires": [{ "type": "arch.sw", "slug": "amd64" }]
                },
                {
                    "data": { "arch": "i386" },
                    "requires": [{ "type": "arch.sw", "slug": "i386" }]
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.body.variants.len(), 2);
        assert_eq!(
            contract.body.variants[0].data,
            Some(json!({"arch": "amd64"}))
        );
        assert_eq!(contract.body.variants[0].requires.len(), 1);
        assert_eq!(contract.body.data, Some(json!({"libc": "musl-libc"})));
    }

    #[test]
    fn round_trip_contract_with_variants() {
        let input = json!({
            "type": "blob",
            "slug": "nodejs-{{data.arch}}",
            "name": "Node.js",
            "data": { "libc": "musl-libc" },
            "variants": [
                {
                    "data": { "arch": "amd64" },
                    "requires": [{ "type": "arch.sw", "slug": "amd64" }]
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_nested_variants() {
        let json = json!({
            "type": "blob",
            "slug": "nodejs",
            "variants": [
                {
                    "data": { "arch": "amd64" },
                    "variants": [
                        { "version": "6.3.0" },
                        { "version": "6.4.0" }
                    ]
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.body.variants.len(), 1);
        assert_eq!(contract.body.variants[0].variants.len(), 2);
        assert_eq!(
            contract.body.variants[0].variants[0]
                .version
                .as_ref()
                .unwrap()
                .to_string(),
            "6.3.0"
        );
    }

    #[test]
    fn deserialize_contract_with_extra_fields() {
        let json = json!({
            "type": "hw.device-type",
            "slug": "am571x-evm",
            "name": "AM571X-EVM",
            "arch": "armv7hf"
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.kind.as_str(), "hw.device-type");
        assert_eq!(contract.extra.get("arch").unwrap(), "armv7hf");
    }

    #[test]
    fn round_trip_contract_with_extra_fields() {
        let input = json!({
            "type": "hw.device-type",
            "slug": "am571x-evm",
            "name": "AM571X-EVM",
            "arch": "armv7hf"
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_contract_with_assets() {
        let json = json!({
            "type": "sw.blob",
            "slug": "firmware",
            "assets": {
                "binary": {
                    "url": "https://example.com/firmware.bin",
                    "checksum": "abc123",
                    "checksumType": "sha256"
                }
            }
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.body.assets.len(), 1);
        let binary = &contract.body.assets["binary"];
        assert_eq!(binary.url, "https://example.com/firmware.bin");
        assert_eq!(binary.checksum.as_deref(), Some("abc123"));
        assert_eq!(binary.checksum_type.as_deref(), Some("sha256"));
    }

    #[test]
    fn round_trip_contract_with_assets() {
        let input = json!({
            "type": "sw.blob",
            "slug": "firmware",
            "assets": {
                "binary": {
                    "url": "https://example.com/firmware.bin",
                    "checksum": "abc123",
                    "checksumType": "sha256"
                }
            }
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_contract_with_canonical_slug() {
        let json = json!({
            "type": "hw.device-type",
            "slug": "rpi",
            "canonicalSlug": "raspberrypi"
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.body.slug.as_ref().unwrap().as_str(), "rpi");
        assert_eq!(
            contract.canonical_slug.as_ref().unwrap().as_str(),
            "raspberrypi"
        );
    }

    #[test]
    fn deserialize_contract_with_mixed_requires() {
        let json = json!({
            "type": "sw.stack",
            "slug": "test",
            "requires": [
                { "type": "hw.device-type", "slug": "intel-nuc" },
                { "type": "arch.sw", "slug": "amd64" },
                {
                    "or": [
                        { "type": "sw.os", "slug": "debian" },
                        { "type": "sw.os", "slug": "ubuntu" }
                    ]
                },
                {
                    "not": [
                        { "type": "sw.os", "slug": "windows" }
                    ]
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.body.requires.len(), 4);
        assert!(matches!(&contract.body.requires[0], Requirement::Match(_)));
        assert!(matches!(&contract.body.requires[1], Requirement::Match(_)));
        assert!(matches!(&contract.body.requires[2], Requirement::Or(_)));
        assert!(matches!(&contract.body.requires[3], Requirement::Not(_)));
    }

    #[test]
    fn round_trip_contract_with_mixed_requires() {
        let input = json!({
            "type": "sw.stack",
            "slug": "test",
            "requires": [
                { "type": "hw.device-type", "slug": "intel-nuc" },
                {
                    "or": [
                        { "type": "sw.os", "slug": "debian" },
                        { "type": "sw.os", "slug": "ubuntu" }
                    ]
                },
                {
                    "not": [
                        { "type": "sw.os", "slug": "windows" }
                    ]
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }

    #[test]
    fn deserialize_real_universe_contract() {
        let json = json!({
            "slug": "aarch64",
            "type": "arch.sw",
            "name": "aarch64",
            "requires": [
                {
                    "type": "hw.device-type",
                    "data": {
                        "arch": "aarch64"
                    }
                }
            ]
        });

        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.kind.as_str(), "arch.sw");
        assert_eq!(contract.body.slug.as_ref().unwrap().as_str(), "aarch64");
        match &contract.body.requires[0] {
            Requirement::Match(m) => {
                assert_eq!(m.kind.as_str(), "hw.device-type");
                assert_eq!(m.data.as_ref().unwrap(), &json!({"arch": "aarch64"}));
            }
            _ => panic!("expected Match variant"),
        }
    }

    #[test]
    fn deserialize_only_type_required() {
        let json = json!({"type": "test"});
        let contract: RawContract = serde_json::from_value(json).unwrap();
        assert_eq!(contract.kind.as_str(), "test");
        assert_eq!(contract.body.slug, None);
    }

    #[test]
    fn deserialize_fails_without_type() {
        let json = json!({"slug": "test"});
        let result: Result<RawContract, _> = serde_json::from_value(json);
        assert!(result.is_err());
    }

    #[test]
    fn type_constants_are_correct() {
        assert_eq!(UNIVERSE, "meta.universe");
    }

    #[test]
    fn contract_type_display() {
        let ct = "sw.os";
        assert_eq!(format!("{ct}"), "sw.os");
    }

    #[test]
    fn slug_display() {
        let s = "debian";
        assert_eq!(format!("{s}"), "debian");
    }

    #[test]
    fn version_display() {
        let v = Version::new("1.2.3");
        assert_eq!(format!("{v}"), "1.2.3");
    }

    #[test]
    fn version_req_display() {
        let vr = VersionReq::new(">=1.0.0");
        assert_eq!(format!("{vr}"), ">=1.0.0");
    }

    #[test]
    fn round_trip_full_contract() {
        let input = json!({
            "type": "sw.os",
            "slug": "debian",
            "version": "wheezy",
            "name": "Debian Wheezy",
            "description": "A Linux distribution",
            "aliases": ["deb-wheezy"],
            "canonicalSlug": "debian",
            "data": {
                "libc": "glibc",
                "release": 7
            },
            "assets": {
                "image": {
                    "url": "https://example.com/debian.img",
                    "name": "Debian Image"
                }
            },
            "requires": [
                { "type": "arch.sw", "slug": "amd64" },
                {
                    "or": [
                        { "type": "hw.device-type", "slug": "nuc" },
                        { "type": "hw.device-type", "slug": "pc" }
                    ]
                }
            ],
            "children": {
                "sw": {
                    "package": {
                        "type": "sw.package",
                        "slug": "apt",
                        "version": "1.0"
                    }
                }
            },
            "variants": [
                { "version": "jessie" }
            ],
            "custom_field": "custom_value",
            "nested_custom": { "a": 1, "b": [2, 3] }
        });

        let contract: RawContract = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&contract).unwrap();
        assert_eq!(input, output);
    }
}
