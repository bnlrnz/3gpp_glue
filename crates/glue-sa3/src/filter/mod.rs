//! SA3 filter language AST, legacy parser and structured builder (S5-05).
//!
//! The legacy SA3 Document Manager supported a small filter language:
//! `field=value1,value2` conditions, `~` negation, left-to-right `&`/`|`
//! without precedence, quoted multi-word keywords, and a simple fallback path
//! used whenever the raw filter did not contain any of `&`, `|`, `~`.
//!
//! This module ports parsing and representation, evaluates [`FilterPlan`]s
//! over typed TDoc rows and exposes the legacy filter-options helpers.
//!
//! * [`ast`] — [`Field`], [`Condition`], [`BoolOp`], [`BooleanFilter`],
//!   [`SimpleFilters`], [`FilterPlan`] and fallback-chain types.
//! * [`parse`] — legacy keyword/boolean/simple parsers and
//!   [`parse_legacy_filter`].
//! * [`builder`] — structured [`FilterBuilder`] and AST-to-legacy-text
//!   rendering.
//! * [`eval`] — row evaluator preserving legacy boolean, simple OR and AND
//!   fallback semantics.
//! * [`options`] — re-exported [`FilterOptions`] helpers from S5-03.

pub mod ast;
pub mod builder;
pub mod eval;
pub mod options;
pub mod parse;

pub use ast::*;
pub use builder::*;
pub use eval::*;
pub use options::*;
pub use parse::*;
