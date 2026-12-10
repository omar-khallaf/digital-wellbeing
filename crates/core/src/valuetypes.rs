use serde::{Deserialize, Serialize, de};
use zvariant::{Type, Value};

/// Application identifier (e.g. "firefox", "Code", "org.gnome.gedit").
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Type, Value)]
#[zvariant(signature = "s")]
pub struct AppClass(String);

impl AppClass {
    /// Validate and construct. Rejects empty strings.
    pub fn new(s: &str) -> Result<Self, Error> {
        if s.is_empty() {
            return Err(Error::EmptyAppClass);
        }
        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for AppClass {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AppClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Window title string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Type, Value)]
#[zvariant(signature = "s")]
pub struct WindowTitle(String);

impl WindowTitle {
    /// Construct with character-aware trimming to a maximum of 256 characters.
    ///
    /// Uses `.chars().take(256)` so multi-byte / multi-code-point
    /// characters are never truncated mid-sequence. Titles exceeding
    /// 256 characters (not bytes) are silently truncated at the char boundary.
    /// An additional 1024-byte CHECK constraint in the database acts as
    /// a safety ceiling for unusually wide characters.
    pub fn new(s: &str) -> Self {
        Self(s.chars().take(256).collect::<String>())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type, Value)]
#[zvariant(signature = "u")]
pub struct Pid(pub u32);

/// Policy identifier (SQLite row id).
///
/// # Wire format
/// Explicit `x` (INT64) signature to match serde's i64 serialization.
/// Do NOT use `t` (UINT64) — that would disagree with serde and cause
/// "incorrect type" errors in the D-Bus Value deserialization path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type, Value)]
#[zvariant(signature = "x")]
pub struct PolicyId(pub i64);

/// Fixed category discriminant (no SQLite row id, no DB table).
///
/// Stored as `u8` in the database and serialized as `y` (BYTE) over D-Bus.
/// [`Display`] returns the human-readable category name for display/UI use.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Type, Value)]
#[zvariant(signature = "y")]
pub enum Category {
    Productivity = 0,
    Communication = 1,
    Entertainment = 2,
    Social = 3,
    Development = 4,
    Utilities = 5,
    Uncategorized = 6,
}

impl Category {
    /// All variants in discriminant order.
    pub const ALL: [Category; 7] = [
        Category::Productivity,
        Category::Communication,
        Category::Entertainment,
        Category::Social,
        Category::Development,
        Category::Utilities,
        Category::Uncategorized,
    ];

    /// Static display name.
    pub const fn name(self) -> &'static str {
        match self {
            Category::Productivity => "Productivity",
            Category::Communication => "Communication",
            Category::Entertainment => "Entertainment",
            Category::Social => "Social",
            Category::Development => "Development",
            Category::Utilities => "Utilities",
            Category::Uncategorized => "Uncategorized",
        }
    }

    /// Static hex color string.
    pub const fn color(self) -> &'static str {
        match self {
            Category::Productivity => "#4CAF50",
            Category::Communication => "#2196F3",
            Category::Entertainment => "#FF9800",
            Category::Social => "#E91E63",
            Category::Development => "#9C27B0",
            Category::Utilities => "#607D8B",
            Category::Uncategorized => "#9E9E9E",
        }
    }

    /// Static icon name.
    pub const fn icon(self) -> &'static str {
        match self {
            Category::Productivity => "terminal",
            Category::Communication => "chat",
            Category::Entertainment => "games",
            Category::Social => "globe",
            Category::Development => "code",
            Category::Utilities => "settings",
            Category::Uncategorized => "help",
        }
    }

    /// Parse a category name string into a [`Category`] variant.
    /// Unknown names map to [`Category::Uncategorized`].
    pub fn from_name(name: &str) -> Self {
        match name {
            "Productivity" => Category::Productivity,
            "Communication" => Category::Communication,
            "Entertainment" => Category::Entertainment,
            "Social" => Category::Social,
            "Development" => Category::Development,
            "Utilities" => Category::Utilities,
            _ => Category::Uncategorized,
        }
    }
}

impl From<Category> for u8 {
    fn from(c: Category) -> Self {
        c as u8
    }
}

impl From<Category> for i32 {
    fn from(c: Category) -> Self {
        c as i32
    }
}

impl TryFrom<u8> for Category {
    type Error = &'static str;

    fn try_from(v: u8) -> Result<Self, Self::Error> {
        match v {
            0 => Ok(Category::Productivity),
            1 => Ok(Category::Communication),
            2 => Ok(Category::Entertainment),
            3 => Ok(Category::Social),
            4 => Ok(Category::Development),
            5 => Ok(Category::Utilities),
            6 => Ok(Category::Uncategorized),
            _ => Err("unknown Category discriminant"),
        }
    }
}

impl TryFrom<i32> for Category {
    type Error = &'static str;

    fn try_from(v: i32) -> Result<Self, Self::Error> {
        if !(0..=6).contains(&v) {
            Err("unknown Category discriminant")
        } else {
            Category::try_from(v as u8)
        }
    }
}

impl std::fmt::Display for Category {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Default is [`Category::Uncategorized`].
impl Default for Category {
    fn default() -> Self {
        Category::Uncategorized
    }
}

impl serde::Serialize for Category {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(*self as u8)
    }
}

impl<'de> serde::Deserialize<'de> for Category {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = u8::deserialize(deserializer)?;
        Category::try_from(v).map_err(de::Error::custom)
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Type, Value,
)]
#[zvariant(signature = "x")]
pub struct DurationSecs(pub i64);

impl DurationSecs {
    pub fn as_secs(&self) -> i64 {
        self.0
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Type, Value,
)]
#[zvariant(signature = "u")]
pub struct Uid(pub u32);

/// Inclusive date range for usage queries.
///
/// `start` and `end` are calendar dates (no time component). The range is
/// validated at construction time so `start > end` is impossible at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DateRange {
    pub start: chrono::NaiveDate,
    pub end: chrono::NaiveDate,
}

impl DateRange {
    /// Last N days including today.
    pub fn last_n_days(n: u32) -> Self {
        let today = chrono::Utc::now().date_naive();
        let start = today - chrono::Days::new((n - 1) as u64);
        Self { start, end: today }
    }

    pub fn validate(self) -> Result<(), Error> {
        if self.start > self.end {
            return Err(Error::InvalidArgument("DateRange start must be <= end"));
        }
        Ok(())
    }

    /// Preset ranges: 7, 30, 90 days.
    pub fn presets() -> [Self; 3] {
        [
            Self::last_n_days(7),
            Self::last_n_days(30),
            Self::last_n_days(90),
        ]
    }

    /// Format as `%Y-%m-%d` for D-Bus / SQL queries.
    pub fn start_str(&self) -> String {
        self.start.format("%Y-%m-%d").to_string()
    }
    pub fn end_str(&self) -> String {
        self.end.format("%Y-%m-%d").to_string()
    }
}

/// Opaque plugin instance identifier (unique D-Bus bus name, e.g. ":1.123").
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Type, Value)]
#[zvariant(signature = "s")]
pub struct PluginInstanceId(String);

impl PluginInstanceId {
    /// Build from the plugin's unique D-Bus bus name (`header.sender()`).
    pub fn new(bus_name: &str) -> Self {
        Self(bus_name.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for PluginInstanceId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Domain pattern for domain-targeted policies.
///
/// Suffix semantics: `youtube.com` matches `youtube.com` and
/// `www.youtube.com`, but not `xyoutube.com`. No regex support.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Type, Value)]
#[zvariant(signature = "s")]
pub struct DomainPattern(String);

/// Deserialization delegates to [`DomainPattern::new`] so unvalidated
/// strings can never construct an invalid pattern past the boundary.
impl<'de> Deserialize<'de> for DomainPattern {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        DomainPattern::new(&raw).map_err(de::Error::custom)
    }
}

/// Characters forbidden in a normalized domain pattern.
const DOMAIN_FORBIDDEN: &[char] = &[
    '/', ':', '*', '?', '#', '[', ']', '@', '!', '$', '&', '\'', '(', ')', '+', ',', ';', '=', '^',
    '_', '~', '%',
];

/// Trim, lowercase, and strip one leading `*.` or `.` plus one trailing `.`.
/// Mutates the single `to_lowercase` allocation in place (no second copy).
fn normalize_domain(s: &str) -> String {
    let mut normalized = s.trim().to_lowercase();
    if normalized.starts_with("*.") {
        normalized.drain(..2);
    }
    if normalized.starts_with('.') {
        normalized.drain(..1);
    }
    if normalized.ends_with('.') {
        normalized.pop();
    }
    normalized
}

/// Whether `s` is already in normalized form (valid, lowercase, no
/// trim/prefix/suffix residue) — i.e. `normalize_domain(s) == s`.
fn is_normalized_domain(s: &str) -> bool {
    validate_domain(s).is_ok() && !s.chars().any(|c| c.is_uppercase())
}

/// Reject empty results, whitespace/forbidden chars, and empty labels.
fn validate_domain(normalized: &str) -> Result<(), Error> {
    if normalized.is_empty() {
        return Err(Error::InvalidArgument("DomainPattern cannot be empty"));
    }
    if normalized
        .chars()
        .any(|c| c.is_whitespace() || DOMAIN_FORBIDDEN.contains(&c))
    {
        return Err(Error::InvalidArgument(
            "DomainPattern contains forbidden characters",
        ));
    }
    if normalized.split('.').any(|label| label.is_empty()) {
        return Err(Error::InvalidArgument(
            "DomainPattern contains an empty label",
        ));
    }
    Ok(())
}

impl DomainPattern {
    /// Validate and construct, normalizing case and wildcard/dot prefixes.
    pub fn new(s: &str) -> Result<Self, Error> {
        let normalized = normalize_domain(s);
        validate_domain(&normalized)?;
        Ok(Self(normalized))
    }

    /// Construct from a stored value that was validated and normalized
    /// at the write boundary (database rows). Skips the normalize
    /// allocation; values that are not already normalized fall back to
    /// `"unknown"`, the same fallback DB reads use for unreadable rows.
    /// External input must go through [`DomainPattern::new`] instead.
    pub fn from_normalized(s: &str) -> Self {
        if is_normalized_domain(s) {
            Self(s.to_owned())
        } else {
            Self("unknown".to_owned())
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `other` equals this pattern or is a subdomain of it.
    pub fn matches(&self, other: &DomainPattern) -> bool {
        if other.0 == self.0 {
            return true;
        }
        let suffix_start = other.0.len().checked_sub(self.0.len() + 1);
        match suffix_start {
            Some(idx) => other.0.as_bytes()[idx] == b'.' && other.0.ends_with(self.0.as_str()),
            None => false,
        }
    }

    /// Labels in reverse order, dot-joined (e.g. `com.youtube.www`).
    pub fn reversed(&self) -> String {
        self.0.split('.').rev().collect::<Vec<_>>().join(".")
    }
}

impl AsRef<str> for DomainPattern {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DomainPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

use crate::error::Error;

#[cfg(test)]
mod tests {
    use super::*;

    fn pat(s: &str) -> DomainPattern {
        DomainPattern::new(s).unwrap()
    }

    #[test]
    fn domain_pattern_normalizes_case_and_wildcard_prefixes() {
        // Given-When-Then: canonical inputs normalize to the bare lowercase host.
        assert_eq!(pat("youtube.com").as_str(), "youtube.com");
        assert_eq!(pat("YouTube.COM").as_str(), "youtube.com");
        assert_eq!(pat("*.youtube.com").as_str(), "youtube.com");
        assert_eq!(pat(".youtube.com").as_str(), "youtube.com");
        assert_eq!(pat("  youtube.com  ").as_str(), "youtube.com");
        assert_eq!(pat("youtube.com.").as_str(), "youtube.com");
        assert_eq!(pat("*.www.YouTube.com.").as_str(), "www.youtube.com");
    }

    #[test]
    fn domain_pattern_rejects_invalid_inputs() {
        // Given each forbidden shape, When constructed, Then it is rejected.
        for bad in [
            "",
            "   ",
            "you tube.com",
            "youtube.com/path",
            "youtube.com:8080",
            "you*.com",
            "a..b.com",
            ".",
            "*.",
            "youtube..com",
            "..youtube.com",
            "youtube.com..",
            "exa mple.com",
            "a_b.com",
            "a?b.com",
            "a#b.com",
            "a%b.com",
            "_",
            "?",
        ] {
            assert!(
                DomainPattern::new(bad).is_err(),
                "expected rejection: {bad:?}"
            );
        }
    }

    #[test]
    fn domain_pattern_matches_exact_and_subdomain_only() {
        // Given pattern youtube.com, When matched, Then exact + subdomains pass.
        let pattern = pat("youtube.com");
        assert!(pattern.matches(&pat("youtube.com")));
        assert!(pattern.matches(&pat("www.youtube.com")));
        assert!(pattern.matches(&pat("a.b.youtube.com")));
        assert!(!pattern.matches(&pat("xyoutube.com")));
        assert!(!pattern.matches(&pat("youtube.co")));
        assert!(!pattern.matches(&pat("youtube.com.evil.com")));
        assert!(!pattern.matches(&pat("notyoutube.com")));
        // Multibyte labels must not panic on byte-boundary arithmetic.
        let cafe = pat("café.com");
        assert!(cafe.matches(&pat("www.café.com")));
        assert!(!cafe.matches(&pat("xcafé.com")));
    }

    #[test]
    fn domain_pattern_from_normalized_accepts_only_normalized_values() {
        // Given stored normalized values, When constructed via the
        // stored-row path, Then they round-trip unchanged.
        assert_eq!(
            DomainPattern::from_normalized("youtube.com").as_str(),
            "youtube.com"
        );
        assert_eq!(
            DomainPattern::from_normalized("localhost").as_str(),
            "localhost"
        );
        // Given non-normalized or invalid stored values, Then they fall
        // back to "unknown" (never an unnormalized instance).
        for bad in [
            "YouTube.COM",
            "*.youtube.com",
            ".youtube.com",
            "youtube.com.",
            "you tube.com",
            "a..b.com",
            "",
        ] {
            assert_eq!(
                DomainPattern::from_normalized(bad).as_str(),
                "unknown",
                "expected fallback: {bad:?}"
            );
        }
    }

    #[test]
    fn domain_pattern_reversed_reverses_labels() {
        assert_eq!(pat("www.youtube.com").reversed(), "com.youtube.www");
        assert_eq!(pat("youtube.com").reversed(), "com.youtube");
        assert_eq!(pat("localhost").reversed(), "localhost");
    }
}
