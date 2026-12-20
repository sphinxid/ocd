//! A port of the acorn 8.15 JavaScript parser, with acorn 8.16's parser changes (psychoscript's acorn since opencode
//! 2.5.1): `return` in a class static block, and `using` declarations bare in a `switch` case, in a statement position,
//! or before `in`, `instanceof` or a `for` head's `of`. Its identifier tables stay at 8.15's Unicode version.
//!
//! The parser runs with the options upstream `@opencode/codemode` passes to acorn: `ecmaVersion: "latest"`,
//! `sourceType: "script"`, `allowReturnOutsideFunction: true`, `allowAwaitOutsideFunction: true`,
//! `allowImportExportEverywhere: true` (2.2.6+: import and export declarations parse anywhere, `import.meta` too),
//! `locations: true`. It accepts exactly the programs acorn accepts and fails with acorn's error message and position
//! otherwise, including acorn's validation of regular expression literals.
//!
//! Like acorn, it works on UTF-16 code units: every offset and column (in [`crate::ast::Loc`] and in [`ParseError`])
//! counts UTF-16 code units.
//!
//! The one deliberate difference is nesting depth: where acorn would eventually throw a `RangeError` on node's stack,
//! this parser fails with `Maximum call stack size exceeded (line:column)` once nesting exceeds a fixed limit that is
//! above every depth acorn handles (except member/call chains longer than 10 000 links, which acorn parses
//! iteratively). The parser is recursive and needs up to a few hundred MB of stack at that limit in debug builds
//! (tens of MB in release), so parse on a thread with a large stack, as the interpreter thread does.
//!
//! Module layout follows acorn's sources: `tokenizer` (with `tokentype` and the token contexts), `statement`,
//! `expression`, `lval` (patterns and lvalue checks), `state` (parser state, scopes, utilities), `regexp` (the regular
//! expression validator, with `unicode_data`), `chars`/`id_tables` (character classes), and `node` (internal node
//! shapes and number helpers). `estree` dumps the AST as normalized ESTree JSON for the acorn comparison tests.

mod chars;
mod estree;
mod expression;
mod id_tables;
mod lval;
mod node;
mod regexp;
mod state;
mod statement;
mod tokenizer;
mod tokentype;
mod typescript;
mod unicode_data;

use std::fmt;

#[doc(hidden)]
pub use estree::{to_estree, to_estree_full};

/// A syntax error, as acorn reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    /// acorn's `SyntaxError.message`: the error text followed by ` (line:column)`.
    pub message: String,
    /// UTF-16 offset of the error (acorn's `err.pos`).
    pub pos: u32,
    /// 1-based line of the error (acorn's `err.loc.line`).
    pub line: u32,
    /// 0-based UTF-16 column of the error (acorn's `err.loc.column`).
    pub column: u32,
    /// The nesting-depth guard fired: upstream overflows the host stack here (a `RangeError`, not a syntax error).
    pub depth: bool,
    /// TypeScript mode refused valid TypeScript that has runtime meaning (an `UnsupportedSyntax` diagnostic, without a
    /// code frame); `message` is then the reason alone, without acorn's ` (line:column)`.
    pub unsupported: bool,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}

/// Validates a regular expression source with acorn's rules (as `new RegExp(pattern, flags)` sees it); `Err` is the
/// reason acorn appends after `Invalid regular expression: /<source>/: `.
pub fn validate_regexp(pattern: &str, flags: &str) -> Result<(), String> {
    regexp::validate_regexp_pattern(&pattern.encode_utf16().collect::<Vec<u16>>(), flags)
}

/// Parses a script the way upstream codemode's acorn call does.
pub fn parse(source: &str) -> Result<crate::ast::Program, ParseError> {
    state::Parser::new(source).parse_program()
}

/// Parses a script as psychoscript 0.20.0 does with `typescript: true` (its acorn plugin): annotations, `interface`,
/// `type`, `declare`, `as`, `satisfies`, `!`, generics and the other type-only syntax are erased, and TypeScript with
/// runtime meaning (`enum`, namespaces with values, parameter properties, decorators, `import =`, `export =`, `<T>x`)
/// fails with [`ParseError::unsupported`] set.
pub fn parse_typescript(source: &str) -> Result<crate::ast::Program, ParseError> {
    let mut parser = state::Parser::new(source);
    parser.typescript = true;
    parser.parse_program()
}

/// [`parse`], or [`parse_typescript`] when `typescript` is set.
pub fn parse_with(source: &str, typescript: bool) -> Result<crate::ast::Program, ParseError> {
    if typescript { parse_typescript(source) } else { parse(source) }
}

/// Whether `source` parses as a classic script (`new vm.Script(source)` compiles it): acorn's defaults, so a
/// `return` or `await` outside a function, `import`/`export` declarations and `import.meta` are syntax errors. The
/// parser recurses, so call it on a thread with a large stack.
pub fn compiles_as_script(source: &str) -> bool {
    let mut parser = state::Parser::new(source);
    parser.classic = true;
    parser.parse_program().is_ok()
}

/// A function or class node the parser made, collected while [`collect_nodes`] runs (session snapshots find a
/// function by where it stands in its cell's source).
#[derive(Clone)]
pub enum Node {
    Function(std::rc::Rc<crate::ast::Function>),
    Class(std::rc::Rc<crate::ast::Class>),
}

thread_local! {
    static NODES: std::cell::RefCell<Option<Vec<Node>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `f` (a parse) and returns what it gave with every function and class node it made.
pub fn collect_nodes<T>(f: impl FnOnce() -> T) -> (T, Vec<Node>) {
    let previous = NODES.with(|n| n.borrow_mut().replace(Vec::new()));
    let out = f();
    let nodes = NODES.with(|n| std::mem::replace(&mut *n.borrow_mut(), previous)).unwrap_or_default();
    (out, nodes)
}

/// How many nodes [`collect_nodes`] holds so far, so a TypeScript backtrack can drop the ones its failed attempt made.
pub(super) fn noted_len() -> usize {
    NODES.with(|n| n.borrow().as_ref().map_or(0, Vec::len))
}

pub(super) fn truncate_noted(len: usize) {
    NODES.with(|n| {
        if let Some(nodes) = n.borrow_mut().as_mut() {
            nodes.truncate(len);
        }
    });
}

pub(crate) fn note_function(f: std::rc::Rc<crate::ast::Function>) -> std::rc::Rc<crate::ast::Function> {
    NODES.with(|n| {
        if let Some(nodes) = n.borrow_mut().as_mut() {
            nodes.push(Node::Function(f.clone()));
        }
    });
    f
}

pub(crate) fn note_class(c: std::rc::Rc<crate::ast::Class>) -> std::rc::Rc<crate::ast::Class> {
    NODES.with(|n| {
        if let Some(nodes) = n.borrow_mut().as_mut() {
            nodes.push(Node::Class(c.clone()));
        }
    });
    c
}
