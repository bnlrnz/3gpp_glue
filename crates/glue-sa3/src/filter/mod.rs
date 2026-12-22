//! SA3 filter language AST, legacy parser and structured builder (S5-05).
//!
//! The legacy SA3 Document Manager supported a small filter language:
//! `field=value1,value2` conditions, `~` negation, left-to-right `&`/`|`
//! without precedence, quoted multi-word keywords, and a simple fallback path
//! used whenever the raw filter did not contain any of `&`, `|`, `~`.
//!
//! This module ports parsing and representation only; row evaluation lives in
//! `glue-sa3::filter::eval` (S5-06) and consumes the [`FilterPlan`] produced
//! by [`parse_legacy_filter`] without re-parsing the original string.
//!
//! * [`ast`] — [`Field`], [`Condition`], [`BoolOp`], [`BooleanFilter`],
//!   [`SimpleFilters`], [`FilterPlan`] and fallback-chain types.
//! * [`parse`] — legacy keyword/boolean/simple parsers and
//!   [`parse_legacy_filter`].
//! * [`builder`] — structured [`FilterBuilder`] and AST-to-legacy-text
//!   rendering.

pub mod ast;
pub mod builder;
pub mod parse;

pub use ast::*;
pub use builder::*;
pub use parse::*;
