//! The path at which clients reach the server: `[server] base_path` (ADR 0144).
//!
//! One canonical form, from which every other spelling is derived by one rule,
//! identically here and in the web client (`clients/web/src/app-base.ts`):
//!
//! | Use                               | Base `/`     | Base `/axon`       |
//! | --------------------------------- | ------------ | ------------------ |
//! | [`BasePath::as_str`]              | `/`          | `/axon`            |
//! | [`BasePath::href`]                | `/`          | `/axon/`           |
//! | [`BasePath::storage_suffix`]      | none         | `@/axon`           |
//! | [`BasePath::cache_database`]      | `axon-cache` | `axon-cache@/axon` |
//!
//! `tests/fixtures/base-path.json` lists inputs with their canonical form and
//! derived spellings, or their rejection. Every implementation is tested
//! against it, so they cannot drift.
//!
//! Which first segments a base may not use (`v1`, `healthz`, ...) depends on
//! the routes and the web bundle, so that check belongs to `axon-api`, not here.

use std::fmt;

use serde::Deserialize;

/// A validated, normalised base path: `/`, or segments with no trailing slash
/// (`/axon`, `/apps/axon`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct BasePath(String);

/// Why a configured base path was refused.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BasePathError {
    #[error("base path {0:?} must begin with /")]
    NotAbsolute(String),
    #[error("base path {0:?} has an empty segment")]
    EmptySegment(String),
    #[error("base path {0:?} has a . or .. segment")]
    DotSegment(String),
    #[error(
        "base path {input:?} contains {character:?}; segments may use only letters, digits, \
         and - . _ ~"
    )]
    Character { input: String, character: char },
}

impl BasePath {
    /// The root: today's behaviour, and the default.
    pub fn root() -> Self {
        Self("/".to_owned())
    }

    /// Validate and normalise `input` (ADR 0144 section 1).
    ///
    /// It must begin with `/`. One trailing slash is removed, except from `/`
    /// itself. Each segment must be non-empty, must not be `.` or `..`, and may
    /// hold only RFC 3986 unreserved characters, which rules out `?`, `#` and
    /// `%` and anything that would need escaping in HTML or a script.
    pub fn parse(input: &str) -> Result<Self, BasePathError> {
        if input == "/" {
            return Ok(Self::root());
        }
        let Some(rest) = input.strip_prefix('/') else {
            return Err(BasePathError::NotAbsolute(input.to_owned()));
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        for segment in rest.split('/') {
            if segment.is_empty() {
                return Err(BasePathError::EmptySegment(input.to_owned()));
            }
            if segment == "." || segment == ".." {
                return Err(BasePathError::DotSegment(input.to_owned()));
            }
            if let Some(character) = segment
                .chars()
                .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~')))
            {
                return Err(BasePathError::Character {
                    input: input.to_owned(),
                    character,
                });
            }
        }
        Ok(Self(format!("/{rest}")))
    }

    /// The canonical form: `/`, `/axon`, `/apps/axon`.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_root(&self) -> bool {
        self.0 == "/"
    }

    /// The first segment (`axon` of `/axon/x`), or `None` at the root.
    pub fn first_segment(&self) -> Option<&str> {
        let rest = self.0.strip_prefix('/')?;
        let segment = rest.split('/').next()?;
        (!segment.is_empty()).then_some(segment)
    }

    /// The `<base href>` form, which is also the default `web_client_url`:
    /// `/` or `/axon/`.
    pub fn href(&self) -> String {
        if self.is_root() {
            "/".to_owned()
        } else {
            format!("{}/", self.0)
        }
    }

    /// What the web client appends to every `localStorage` and
    /// `sessionStorage` key: empty at the root, so no existing key moves, and
    /// `@/axon` under a base.
    pub fn storage_suffix(&self) -> String {
        if self.is_root() {
            String::new()
        } else {
            format!("@{}", self.0)
        }
    }

    /// The web client's IndexedDB cache database (ADR 0085) for this base.
    pub fn cache_database(&self) -> String {
        format!("axon-cache{}", self.storage_suffix())
    }

    /// `path`, an absolute path on this server (`/bootstrap/X`), as a client
    /// reaches it: `/axon/bootstrap/X` under a base, unchanged at the root.
    pub fn join(&self, path: &str) -> String {
        debug_assert!(path.starts_with('/'), "{path:?} is not an absolute path");
        if self.is_root() {
            path.to_owned()
        } else {
            format!("{}{path}", self.0)
        }
    }

    /// `path` with this base removed, if it is under it (ADR 0144 section 2).
    ///
    /// Segment-aware: under `/axon`, `/axon` becomes `/` and `/axon/x` becomes
    /// `/x`, while `/axonx/y` is not under the base. The root strips nothing.
    pub fn strip<'a>(&self, path: &'a str) -> Option<&'a str> {
        if self.is_root() {
            return None;
        }
        let rest = path.strip_prefix(self.0.as_str())?;
        if rest.is_empty() {
            Some("/")
        } else if rest.starts_with('/') {
            Some(rest)
        } else {
            None
        }
    }
}

impl Default for BasePath {
    fn default() -> Self {
        Self::root()
    }
}

impl TryFrom<String> for BasePath {
    type Error = BasePathError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl fmt::Display for BasePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const FIXTURE: &str = include_str!("../../../tests/fixtures/base-path.json");

    fn fixture() -> Value {
        serde_json::from_str(FIXTURE).expect("fixture is JSON")
    }

    #[test]
    fn valid_fixture_inputs_normalise_and_derive_as_listed() {
        let fixture = fixture();
        let cases = fixture["valid"].as_array().expect("valid cases");
        assert!(!cases.is_empty());
        for case in cases {
            let input = case["input"].as_str().unwrap();
            let base = BasePath::parse(input).unwrap_or_else(|e| panic!("{input:?}: {e}"));
            assert_eq!(base.as_str(), case["canonical"], "{input:?}");
            assert_eq!(base.href(), case["href"], "{input:?}");
            assert_eq!(base.storage_suffix(), case["storage_suffix"], "{input:?}");
            assert_eq!(base.cache_database(), case["cache_database"], "{input:?}");
            // The canonical form is a fixed point.
            assert_eq!(BasePath::parse(base.as_str()).unwrap(), base, "{input:?}");
        }
    }

    #[test]
    fn invalid_fixture_inputs_are_refused_for_the_listed_reason() {
        let fixture = fixture();
        let cases = fixture["invalid"].as_array().expect("invalid cases");
        assert!(!cases.is_empty());
        for case in cases {
            let input = case["input"].as_str().unwrap();
            let error = BasePath::parse(input).expect_err(input);
            let reason = match error {
                BasePathError::NotAbsolute(_) => "does not begin with /",
                BasePathError::EmptySegment(_) => "empty segment",
                BasePathError::DotSegment(_) => "dot segment",
                BasePathError::Character { .. } => "character",
            };
            assert_eq!(reason, case["reason"], "{input:?}");
        }
    }

    #[test]
    fn strip_is_segment_aware() {
        let base = BasePath::parse("/axon").unwrap();
        assert_eq!(base.strip("/axon"), Some("/"));
        assert_eq!(base.strip("/axon/"), Some("/"));
        assert_eq!(base.strip("/axon/v1/rooms"), Some("/v1/rooms"));
        assert_eq!(base.strip("/axonx"), None);
        assert_eq!(base.strip("/axonx/y"), None);
        assert_eq!(base.strip("/v1/rooms"), None);
        assert_eq!(base.strip("/"), None);

        let nested = BasePath::parse("/apps/axon/").unwrap();
        assert_eq!(nested.strip("/apps/axon/healthz"), Some("/healthz"));
        assert_eq!(nested.strip("/apps"), None);
        assert_eq!(nested.strip("/apps/axonx"), None);

        assert_eq!(BasePath::root().strip("/anything"), None);
    }

    #[test]
    fn join_and_first_segment() {
        let base = BasePath::parse("/apps/axon").unwrap();
        assert_eq!(base.join("/bootstrap/X"), "/apps/axon/bootstrap/X");
        assert_eq!(base.first_segment(), Some("apps"));
        assert_eq!(BasePath::root().join("/healthz"), "/healthz");
        assert_eq!(BasePath::root().first_segment(), None);
    }
}
