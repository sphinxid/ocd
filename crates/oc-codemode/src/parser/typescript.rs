//! TypeScript erasure: a port of psychoscript 0.20.0's acorn plugin (`compiler/typescript.js`), which opencode 2.6.4
//! turns on for every Code Mode program (`typescript: true`).
//!
//! Type-only syntax is skipped token by token and leaves nothing in the AST: annotations, `interface`, `type`,
//! `declare` and other ambient code, type-only namespaces, imports and exports, overload signatures, class member
//! modifiers, `!`, `as`, `satisfies`, type arguments and instantiation expressions, and arrow functions with typed
//! parameters. TypeScript that has runtime meaning fails with an [`PErr::Unsupported`] error (psychoscript's
//! `UnsupportedTsError`): `enum`, namespaces with values, parameter properties, decorators, `import =`, `export =` and
//! `<T>x` assertions.
//!
//! Like the plugin, the parser backtracks: [`Parser::ts_try`] saves the whole parser state (scopes and private names
//! included), runs an attempt, and restores the state when the attempt fails with a syntax error. Positions where an
//! attempt failed are remembered so that nested attempts are never retried exponentially, and the parentheses of an
//! expression are scanned once (`ts_scan_parens`) to decide which can start an arrow with types.
//!
//! The plugin overrides acorn's methods; here the overrides are `if self.typescript` branches in the statement and
//! expression parsers, and the helpers below.

use super::chars::has_line_break;
use super::node::InFor;
use super::state::{Label, PErr, Parser, Pos, PrivateNameScope, R, Scope, TokVal};
use super::tokentype::{Ctx, TT};
use crate::ast::{self, ExportDecl, ExportSpec, Ident, Loc, ModuleName, Stmt};
use std::collections::{HashMap, HashSet};

/// The type of the placeholder a statement parser returns for an erased declaration; statement lists drop it.
pub(super) const ERASED: &str = "TsErasedStatement";

/// The refusals (`TS_UNSUPPORTED`).
pub(super) const ENUM: &str = "TypeScript enums are not supported. Use a plain object instead.";
pub(super) const NAMESPACE: &str = "TypeScript namespaces with runtime values are not supported.";
pub(super) const PARAMETER_PROPERTY: &str =
    "TypeScript parameter properties are not supported. Declare and assign the field in the constructor instead.";
pub(super) const DECORATOR: &str = "Decorators are not supported.";
pub(super) const IMPORT_EQUALS: &str = "TypeScript 'import =' declarations are not supported.";
pub(super) const EXPORT_ASSIGNMENT: &str = "TypeScript 'export =' declarations are not supported.";
pub(super) const ANGLE_BRACKET_ASSERTION: &str = "Angle-bracket type assertions are not supported. Use 'as' instead.";

const CLASS_MODIFIERS: &[&str] =
    &["public", "private", "protected", "readonly", "override", "abstract", "declare", "static"];
const PARAM_MODIFIERS: &[&str] = &["public", "private", "protected", "readonly", "override"];
const TYPE_DECLARATION_STARTERS: &[&str] = &[
    "const",
    "let",
    "var",
    "function",
    "async",
    "class",
    "abstract",
    "interface",
    "type",
    "enum",
    "namespace",
    "module",
    "global",
];

/// Whether a class method the parser is about to read may, or must, be a body-less signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum Signature {
    #[default]
    None,
    Allowed,
    Required,
}

/// The plugin's own parser fields. They are not part of a backtracking snapshot: the memo sets keep what failed
/// across attempts, and the flags are put back by the code that sets them.
#[derive(Debug, Default)]
pub(super) struct TsFlags {
    pub in_constructor_params: bool,
    pub in_ambient: bool,
    /// The type being skipped is a conditional type's `extends` operand, where no conditional type may start.
    pub no_conditional: bool,
    /// Where the conditional consequent being parsed starts, or the expression body of an arrow that starts one.
    pub consequent_start: Option<usize>,
    /// Whether the `(` at each scanned position may start an arrow that needs TypeScript parsing.
    pub paren_arrow: HashMap<usize, bool>,
    /// Arrow attempts that already failed: (token start, in a `for` head, starts a consequent).
    pub arrow_failed: HashSet<(usize, bool, bool)>,
    /// Positions where a `(` is known not to start a function type.
    pub fn_type_failed: HashSet<usize>,
    /// `infer X extends` constraints that already failed, by position and whether they are in an `extends` operand.
    pub infer_failed: HashSet<(usize, bool)>,
    /// Positions of a `<` known not to start type arguments in a type, and in an expression.
    pub type_args_failed: HashSet<usize>,
    pub expr_type_args_failed: HashSet<usize>,
    /// Whether the class method `parse_method` is about to parse may, or must, be a body-less signature.
    pub method_signature: Signature,
}

/// The tokenizer's state, which is all a lookahead that only reads tokens changes.
pub(super) struct TokenState {
    pos: usize,
    cur_line: u32,
    line_start: usize,
    start: usize,
    end: usize,
    start_loc: Pos,
    last_tok_start: usize,
    last_tok_end: usize,
    last_tok_start_loc: Pos,
    ty: TT,
    value: TokVal,
    contains_esc: bool,
    expr_allowed: bool,
    in_template_element: bool,
    context: Vec<Ctx>,
}

/// The whole parser state (`tsSaveState`).
pub(super) struct ParserState {
    tokens: TokenState,
    strict: bool,
    potential_arrow_at: i64,
    potential_arrow_in_for_await: bool,
    yield_pos: usize,
    await_pos: usize,
    await_ident_pos: usize,
    labels: Vec<Label>,
    scope_stack: Vec<Scope>,
    private_name_stack: Vec<PrivateNameScope>,
    depth: u32,
    last_class_id: Option<Ident>,
    oversized_bigint: Option<Loc>,
    noted: usize,
}

/// Tokens that may follow an instantiation expression `expr<T>` without making `<` a comparison
/// (`isInstantiationFollower`). `=` is left out, as tsc does: a `>=` never closes type arguments in an expression.
pub(super) fn is_instantiation_follower(p: &Parser) -> bool {
    if p.can_insert_semicolon() {
        return true;
    }
    matches!(
        p.ty,
        TT::Eof
            | TT::Semi
            | TT::Comma
            | TT::ParenR
            | TT::BracketR
            | TT::BraceR
            | TT::Colon
            | TT::Question
            | TT::Dot
            | TT::QuestionDot
            | TT::Equality
            | TT::LogicalAnd
            | TT::LogicalOr
            | TT::Coalesce
            | TT::In
            | TT::Instanceof
    ) || (p.ty == TT::Name && matches!(p.word_value(), Some("as" | "satisfies")))
}

/// `isMemberNameFollowNotModifier`: after a word, a token that makes the word a member name rather than a modifier.
fn is_member_name_follow_not_modifier(p: &Parser) -> bool {
    matches!(p.ty, TT::ParenL | TT::Eq | TT::Colon | TT::Question | TT::Semi | TT::BraceR)
        || (p.ty == TT::Prefix && p.op_is("!"))
        || p.ts_is_lt()
}

/// The closing bracket for an opening one (`CLOSING_BRACKETS`).
fn closing_bracket(ty: TT) -> Option<TT> {
    match ty {
        TT::BraceL | TT::DollarBraceL => Some(TT::BraceR),
        TT::ParenL => Some(TT::ParenR),
        TT::BracketL => Some(TT::BracketR),
        _ => None,
    }
}

/// Whether a lookahead or attempt failed with a syntax error it may recover from (not a refusal or the nesting
/// guard, which upstream's `tsTryParse` lets through as an `UnsupportedTsError` or a `RangeError`).
fn recoverable(e: &PErr) -> bool {
    matches!(e, PErr::Syntax(e) if !e.depth)
}

impl Parser {
    // ## Errors and state

    /// `tsUnsupported(message, loc)`: refuses valid TypeScript at `at` (the current token when `None`).
    pub(super) fn ts_unsupported(&self, message: &str, at: Option<(usize, Pos)>) -> PErr {
        let (pos, loc) = at.unwrap_or((self.start, self.start_loc));
        PErr::Unsupported(Box::new(super::ParseError {
            message: message.to_string(),
            pos: pos as u32,
            line: loc.line,
            column: loc.column,
            depth: false,
            unsupported: true,
        }))
    }

    /// `tsErased()`: the placeholder for an erased statement.
    pub(super) fn ts_erased(&self) -> Stmt {
        Stmt::Unsupported {
            kind: ERASED,
            loc: Loc {
                line: self.start_loc.line,
                column: self.start_loc.column,
                start: self.start as u32,
                end: self.start as u32,
            },
        }
    }

    pub(super) fn ts_has_line_break_before(&self) -> bool {
        has_line_break(&self.input, self.last_tok_end, self.start)
    }

    pub(super) fn op_is(&self, op: &str) -> bool {
        matches!(&self.value, TokVal::Op(o) if *o == op)
    }

    fn word_is(&self, word: &str) -> bool {
        self.ty == TT::Name && self.word_value() == Some(word)
    }

    fn token_state(&self) -> TokenState {
        TokenState {
            pos: self.pos,
            cur_line: self.cur_line,
            line_start: self.line_start,
            start: self.start,
            end: self.end,
            start_loc: self.start_loc,
            last_tok_start: self.last_tok_start,
            last_tok_end: self.last_tok_end,
            last_tok_start_loc: self.last_tok_start_loc,
            ty: self.ty,
            value: self.value.clone(),
            contains_esc: self.contains_esc,
            expr_allowed: self.expr_allowed,
            in_template_element: self.in_template_element,
            context: self.context.clone(),
        }
    }

    fn restore_tokens(&mut self, s: TokenState) {
        self.pos = s.pos;
        self.cur_line = s.cur_line;
        self.line_start = s.line_start;
        self.start = s.start;
        self.end = s.end;
        self.start_loc = s.start_loc;
        self.last_tok_start = s.last_tok_start;
        self.last_tok_end = s.last_tok_end;
        self.last_tok_start_loc = s.last_tok_start_loc;
        self.ty = s.ty;
        self.value = s.value;
        self.contains_esc = s.contains_esc;
        self.expr_allowed = s.expr_allowed;
        self.in_template_element = s.in_template_element;
        self.context = s.context;
    }

    /// `tsSaveState`.
    pub(super) fn ts_save(&self) -> ParserState {
        ParserState {
            tokens: self.token_state(),
            strict: self.strict,
            potential_arrow_at: self.potential_arrow_at,
            potential_arrow_in_for_await: self.potential_arrow_in_for_await,
            yield_pos: self.yield_pos,
            await_pos: self.await_pos,
            await_ident_pos: self.await_ident_pos,
            labels: self.labels.clone(),
            scope_stack: self.scope_stack.clone(),
            private_name_stack: self.private_name_stack.clone(),
            depth: self.depth,
            last_class_id: self.last_class_id.clone(),
            oversized_bigint: self.oversized_bigint,
            noted: super::noted_len(),
        }
    }

    /// `tsRestoreState`.
    pub(super) fn ts_restore(&mut self, s: ParserState) {
        self.restore_tokens(s.tokens);
        self.strict = s.strict;
        self.potential_arrow_at = s.potential_arrow_at;
        self.potential_arrow_in_for_await = s.potential_arrow_in_for_await;
        self.yield_pos = s.yield_pos;
        self.await_pos = s.await_pos;
        self.await_ident_pos = s.await_ident_pos;
        self.labels = s.labels;
        self.scope_stack = s.scope_stack;
        self.private_name_stack = s.private_name_stack;
        self.depth = s.depth;
        self.last_class_id = s.last_class_id;
        self.oversized_bigint = s.oversized_bigint;
        super::truncate_noted(s.noted);
    }

    /// `tsTryParse`: runs `f`, and on a syntax error puts the parser back as it was and gives `None`.
    pub(super) fn ts_try<T>(&mut self, f: impl FnOnce(&mut Parser) -> R<T>) -> R<Option<T>> {
        let saved = self.ts_save();
        match f(self) {
            Ok(value) => Ok(Some(value)),
            Err(e) => {
                self.ts_restore(saved);
                if recoverable(&e) { Ok(None) } else { Err(e) }
            }
        }
    }

    /// `tsLookAhead`: runs `f` and puts the parser back as it was.
    pub(super) fn ts_look_ahead<T>(&mut self, f: impl FnOnce(&mut Parser) -> R<T>) -> R<T> {
        let saved = self.ts_save();
        let out = f(self);
        self.ts_restore(saved);
        out
    }

    /// `tsLookAhead` for a lookahead that only reads tokens (`next`, `eat` and token tests), which then only needs the
    /// tokenizer's state back.
    pub(super) fn ts_peek(&mut self, f: impl FnOnce(&mut Parser) -> R<bool>) -> R<bool> {
        let saved = self.token_state();
        let out = f(self);
        self.restore_tokens(saved);
        out
    }

    // ## Tokens

    pub(super) fn ts_is_lt(&self) -> bool {
        self.ty == TT::Relational && self.op_is("<")
    }

    pub(super) fn ts_is_gt(&self) -> bool {
        match self.ty {
            TT::Relational => self.op_is(">") || self.op_is(">="),
            TT::BitShift => self.op_is(">>") || self.op_is(">>>"),
            TT::Assign => self.op_is(">>=") || self.op_is(">>>="),
            _ => false,
        }
    }

    /// `tsEatGt`: eats a `>`, splitting `>>`, `>=` and the like into `>` and the rest.
    pub(super) fn ts_eat_gt(&mut self) -> R<bool> {
        if self.ty == TT::Relational && self.op_is(">") {
            // A type never ends right before a regular expression: `x as Box<number> / 2` divides.
            self.expr_allowed = false;
            self.next(false)?;
            return Ok(true);
        }
        if !self.ts_is_gt() {
            return Ok(false);
        }
        let next_pos = self.start + 1;
        self.last_tok_start = self.start;
        self.last_tok_end = next_pos;
        self.last_tok_start_loc = self.start_loc;
        self.pos = next_pos;
        self.expr_allowed = false;
        self.next_token()?;
        Ok(true)
    }

    fn ts_expect_gt(&mut self) -> R<()> {
        if !self.ts_eat_gt()? {
            return Err(self.unexpected());
        }
        Ok(())
    }

    pub(super) fn ts_is_ident_or_keyword(&self) -> bool {
        self.ty == TT::Name || self.ty.is_keyword()
    }

    // ## Types

    pub(super) fn ts_skip_type_annotation(&mut self) -> R<()> {
        if self.eat(TT::Colon)? {
            self.ts_skip_type(true)?;
        }
        Ok(())
    }

    pub(super) fn ts_skip_return_type(&mut self) -> R<()> {
        if self.eat(TT::Colon)? {
            self.ts_skip_type_or_predicate()?;
        }
        Ok(())
    }

    fn ts_skip_type_or_predicate(&mut self) -> R<()> {
        // `asserts x [is T]` or `asserts this [is T]`
        if self.is_contextual("asserts") {
            let matched = self.ts_try(|p| {
                p.next(false)?;
                if p.ts_has_line_break_before() {
                    return Err(p.unexpected());
                }
                if p.ty == TT::This || p.ty == TT::Name {
                    p.next(false)?;
                    if p.is_contextual("is") && !p.ts_has_line_break_before() {
                        p.next(false)?;
                        p.ts_skip_type(true)?;
                    }
                    return Ok(());
                }
                Err(p.unexpected())
            })?;
            if matched.is_some() {
                return Ok(());
            }
        }
        // `x is T` or `this is T`
        if self.ty == TT::This || self.ty == TT::Name {
            let is_pred = self.ts_peek(|p| {
                p.next(false)?;
                Ok(p.is_contextual("is") && !p.ts_has_line_break_before())
            })?;
            if is_pred {
                self.next(false)?;
                self.next(false)?;
                return self.ts_skip_type(true);
            }
        }
        self.ts_skip_type(true)
    }

    pub(super) fn ts_skip_type(&mut self, allow_conditional: bool) -> R<()> {
        self.enter_depth()?;
        let outer = self.ts.no_conditional;
        self.ts.no_conditional = !allow_conditional;
        let result = self.ts_skip_type_inner(allow_conditional);
        self.ts.no_conditional = outer;
        self.exit_depth();
        result
    }

    fn ts_skip_type_inner(&mut self, allow_conditional: bool) -> R<()> {
        if self.ty == TT::ParenL {
            // Parse `(params) => R` once and keep it, instead of looking ahead and parsing the parameters again.
            let start = self.start;
            if !self.ts.fn_type_failed.contains(&start) {
                if self.ts_try(|p| p.ts_skip_fn_or_ctor_type())?.is_some() {
                    return Ok(());
                }
                self.ts.fn_type_failed.insert(start);
            }
        } else if self.ts_is_fn_or_ctor_type()? {
            return self.ts_skip_fn_or_ctor_type();
        }
        self.ts_skip_union_type()?;
        if allow_conditional && self.ty == TT::Extends && !self.ts_has_line_break_before() {
            self.next(false)?;
            self.ts_skip_type(false)?;
            self.expect(TT::Question)?;
            self.ts_skip_type(true)?;
            self.expect(TT::Colon)?;
            self.ts_skip_type(true)?;
        }
        Ok(())
    }

    fn ts_is_fn_or_ctor_type(&mut self) -> R<bool> {
        if self.ty == TT::New || self.ts_is_lt() {
            return Ok(true);
        }
        if self.is_contextual("abstract") {
            return self.ts_peek(|p| {
                p.next(false)?;
                Ok(!p.ts_has_line_break_before() && p.ty == TT::New)
            });
        }
        Ok(false)
    }

    fn ts_skip_type_param_list_tuple(&mut self) -> R<()> {
        self.expect(TT::ParenL)?;
        while self.ty != TT::ParenR {
            if self.eat(TT::Ellipsis)? {
                self.ts_skip_type_param_binding()?;
                if self.eat(TT::Colon)? {
                    self.ts_skip_type(true)?;
                }
                self.eat(TT::Comma)?;
                break;
            }
            self.ts_skip_type_param_binding()?;
            self.eat(TT::Question)?;
            if self.eat(TT::Colon)? {
                self.ts_skip_type(true)?;
            }
            if !self.eat(TT::Comma)? {
                break;
            }
        }
        self.expect(TT::ParenR)
    }

    fn ts_skip_type_param_binding(&mut self) -> R<()> {
        if self.ty == TT::BraceL || self.ty == TT::BracketL {
            return self.ts_skip_balanced(self.ty);
        }
        if self.ty == TT::This || self.ts_is_ident_or_keyword() {
            return self.next(false);
        }
        Err(self.unexpected())
    }

    fn ts_skip_fn_or_ctor_type(&mut self) -> R<()> {
        if self.is_contextual("abstract") {
            self.next(false)?;
        }
        self.eat(TT::New)?;
        if self.ts_is_lt() {
            self.ts_skip_type_parameters()?;
        }
        self.ts_skip_type_param_list_tuple()?;
        self.expect(TT::Arrow)?;
        self.ts_skip_type_or_predicate()
    }

    fn ts_skip_union_type(&mut self) -> R<()> {
        self.eat(TT::BitwiseOr)?;
        self.ts_skip_intersection_type()?;
        while self.eat(TT::BitwiseOr)? {
            self.ts_skip_intersection_type()?;
        }
        Ok(())
    }

    fn ts_skip_intersection_type(&mut self) -> R<()> {
        self.eat(TT::BitwiseAnd)?;
        self.ts_skip_type_operator_or_higher()?;
        while self.eat(TT::BitwiseAnd)? {
            self.ts_skip_type_operator_or_higher()?;
        }
        Ok(())
    }

    fn ts_skip_type_operator_or_higher(&mut self) -> R<()> {
        self.enter_depth()?;
        let result = self.ts_skip_type_operator_or_higher_inner();
        self.exit_depth();
        result
    }

    fn ts_skip_type_operator_or_higher_inner(&mut self) -> R<()> {
        if self.is_contextual("unique") {
            // `unique symbol`; otherwise `unique` is a type name.
            let is_op = self.ts_peek(|p| {
                p.next(false)?;
                Ok(p.is_contextual("symbol") && !p.ts_has_line_break_before())
            })?;
            if is_op {
                self.next(false)?;
                return self.ts_skip_type_operator_or_higher();
            }
        }
        if self.is_contextual("keyof") || self.is_contextual("readonly") {
            let is_readonly = self.word_value() == Some("readonly");
            let is_op = self.ts_peek(|p| {
                p.next(false)?;
                Ok(p.ty != TT::Eof
                    && p.ty != TT::Extends
                    && p.ty != TT::Dot
                    && (is_readonly || p.ty != TT::BracketL)
                    && p.ty != TT::Comma
                    && p.ty != TT::ParenR
                    && p.ty != TT::BracketR
                    && p.ty != TT::BraceR
                    && p.ty != TT::Semi
                    && p.ty != TT::BitwiseOr
                    && p.ty != TT::BitwiseAnd
                    && p.ty != TT::Question
                    && p.ty != TT::Colon
                    && p.ty != TT::Eq
                    && !p.ts_is_gt()
                    && !p.ts_is_lt())
            })?;
            if is_op {
                self.next(false)?;
                return self.ts_skip_type_operator_or_higher();
            }
        }
        if self.is_contextual("infer") {
            let is_infer = self.ts_peek(|p| {
                p.next(false)?;
                Ok(!p.ts_has_line_break_before() && p.ty == TT::Name)
            })?;
            if is_infer {
                self.next(false)?;
                self.next(false)?;
                let in_extends_operand = self.ts.no_conditional;
                let key = (self.start, in_extends_operand);
                if self.ty == TT::Extends && !self.ts.infer_failed.contains(&key) {
                    let has_extends = self.ts_try(|p| {
                        p.next(false)?;
                        p.ts_skip_type(false)?;
                        // Followed by `?`, the `extends` starts a conditional type on `infer T`, unless none may start
                        // here: in `A extends infer T extends U ? X : Y` it is the constraint and the `?` the outer one's.
                        if !in_extends_operand && p.ty == TT::Question {
                            return Err(p.unexpected());
                        }
                        Ok(())
                    })?;
                    if has_extends.is_none() {
                        self.ts.infer_failed.insert(key);
                    }
                }
                return Ok(());
            }
        }
        self.ts_skip_postfix_type()
    }

    fn ts_skip_postfix_type(&mut self) -> R<()> {
        self.ts_skip_primary_type()?;
        while !self.ts_has_line_break_before() && self.ty == TT::BracketL {
            self.next(false)?;
            if !self.eat(TT::BracketR)? {
                self.ts_skip_type(true)?;
                self.expect(TT::BracketR)?;
            }
        }
        Ok(())
    }

    fn ts_skip_primary_type(&mut self) -> R<()> {
        match self.ty {
            TT::ParenL => {
                self.next(false)?;
                self.ts_skip_type(true)?;
                self.expect(TT::ParenR)
            }
            TT::BraceL => self.ts_skip_object_or_mapped_type(),
            TT::BracketL => self.ts_skip_tuple_type(),
            TT::BackQuote => self.ts_skip_template_literal_type(),
            TT::String | TT::Num | TT::True | TT::False | TT::Null | TT::This => self.next(false),
            TT::Void => {
                // `void` is an operator in expressions; as a type, `x as void / 2` divides.
                self.expr_allowed = false;
                self.next(false)
            }
            TT::PlusMin => {
                if self.op_is("-") {
                    self.next(false)?;
                    if self.ty != TT::Num {
                        return Err(self.unexpected());
                    }
                    return self.next(false);
                }
                Err(self.unexpected())
            }
            TT::Typeof => {
                self.next(false)?;
                if self.ty == TT::Import {
                    return self.ts_skip_import_type();
                }
                self.ts_skip_qualified_name()?;
                if self.ts_is_lt() && !self.ts_has_line_break_before() {
                    self.ts_skip_type_arguments()?;
                }
                Ok(())
            }
            TT::Import => self.ts_skip_import_type(),
            TT::Name => {
                // Keywords name a type only after a dot (`NS.default`): `1 satisfies const` is not a type.
                let single_word = if self.contains_esc { None } else { self.word_value().map(str::to_string) };
                let dotted = self.ts_skip_qualified_name()?;
                let is_primitive_keyword = !dotted
                    && matches!(
                        single_word.as_deref(),
                        Some(
                            "any"
                                | "unknown"
                                | "never"
                                | "boolean"
                                | "number"
                                | "bigint"
                                | "string"
                                | "symbol"
                                | "object"
                                | "undefined"
                        )
                    );
                let start = self.start;
                if !is_primitive_keyword
                    && self.ts_is_lt()
                    && !self.ts_has_line_break_before()
                    && !self.ts.type_args_failed.contains(&start)
                    && self.ts_try(|p| p.ts_skip_type_arguments())?.is_none()
                {
                    self.ts.type_args_failed.insert(start);
                }
                Ok(())
            }
            _ => Err(self.unexpected()),
        }
    }

    fn ts_skip_import_type(&mut self) -> R<()> {
        self.expect(TT::Import)?;
        self.expect(TT::ParenL)?;
        self.ts_skip_type(true)?;
        if self.eat(TT::Comma)? && self.ty != TT::ParenR {
            self.ts_skip_type(true)?;
            self.eat(TT::Comma)?;
        }
        self.expect(TT::ParenR)?;
        if self.eat(TT::Dot)? {
            self.ts_skip_qualified_name()?;
        }
        if self.ts_is_lt() && !self.ts_has_line_break_before() {
            self.ts_skip_type_arguments()?;
        }
        Ok(())
    }

    /// Skips `A.B.C`; whether it had a dot.
    fn ts_skip_qualified_name(&mut self) -> R<bool> {
        if !self.ts_is_ident_or_keyword() {
            return Err(self.unexpected());
        }
        self.next(false)?;
        let mut dotted = false;
        while self.eat(TT::Dot)? {
            dotted = true;
            if !self.ts_is_ident_or_keyword() {
                return Err(self.unexpected());
            }
            self.next(false)?;
        }
        Ok(dotted)
    }

    fn ts_skip_template_literal_type(&mut self) -> R<()> {
        self.expect(TT::BackQuote)?;
        // The tokenizer reads template chunks inside the literal; `${Type}` slots are skipped as types.
        while self.ty != TT::BackQuote {
            if self.ty == TT::DollarBraceL {
                self.next(false)?;
                self.ts_skip_type(true)?;
                self.expect(TT::BraceR)?;
            } else if self.ty == TT::Template || self.ty == TT::InvalidTemplate {
                self.next(false)?;
            } else {
                return Err(self.unexpected());
            }
        }
        self.expect(TT::BackQuote)
    }

    fn ts_skip_tuple_type(&mut self) -> R<()> {
        self.expect(TT::BracketL)?;
        while !self.eat(TT::BracketR)? {
            let is_rest = self.eat(TT::Ellipsis)?;
            let is_labeled = self.ts_peek(|p| {
                if !p.ts_is_ident_or_keyword() {
                    return Ok(false);
                }
                p.next(false)?;
                p.eat(TT::Question)?;
                Ok(p.ty == TT::Colon)
            })?;
            if is_labeled {
                self.next(false)?;
                self.eat(TT::Question)?;
                self.expect(TT::Colon)?;
            }
            self.ts_skip_type(true)?;
            if !is_rest {
                self.eat(TT::Question)?;
            }
            if !self.eat(TT::Comma)? {
                self.expect(TT::BracketR)?;
                break;
            }
        }
        Ok(())
    }

    fn ts_skip_object_or_mapped_type(&mut self) -> R<()> {
        self.expect(TT::BraceL)?;
        // Mapped type: { [+|-]? readonly? [K in T (as U)?] [+|-]? ? : V ;? }
        let is_mapped = self.ts_peek(|p| {
            if p.ty == TT::PlusMin {
                p.next(false)?;
            }
            if p.is_contextual("readonly") {
                p.next(false)?;
            }
            if !p.eat(TT::BracketL)? {
                return Ok(false);
            }
            if !p.ts_is_ident_or_keyword() {
                return Ok(false);
            }
            p.next(false)?;
            Ok(p.ty == TT::In)
        })?;
        if is_mapped {
            if self.ty == TT::PlusMin {
                self.next(false)?;
            }
            if self.is_contextual("readonly") {
                self.next(false)?;
            }
            self.expect(TT::BracketL)?;
            self.next(false)?; // the key's name
            self.expect(TT::In)?;
            self.ts_skip_type(true)?;
            if self.eat_contextual("as")? {
                self.ts_skip_type(true)?;
            }
            self.expect(TT::BracketR)?;
            if self.ty == TT::PlusMin {
                self.next(false)?;
            }
            self.eat(TT::Question)?;
            if self.eat(TT::Colon)? {
                self.ts_skip_type(true)?;
            }
            if !self.eat(TT::Semi)? {
                self.eat(TT::Comma)?;
            }
        } else {
            while self.ty != TT::BraceR {
                if self.eat(TT::Semi)? || self.eat(TT::Comma)? {
                    continue;
                }
                self.ts_skip_type_member()?;
                if !self.eat(TT::Semi)? {
                    self.eat(TT::Comma)?;
                }
            }
        }
        // A type never ends right before a regular expression: `x as () => { a: number } / 2` divides. A statement
        // starting with one after an interface still reads it, as `parse_expr_atom` re-reads a `/` there.
        if self.ty != TT::BraceR {
            return Err(self.unexpected());
        }
        self.expr_allowed = false;
        self.next(false)
    }

    fn ts_skip_type_member(&mut self) -> R<()> {
        // Call signature: <T>(...): R
        if self.ty == TT::ParenL || self.ts_is_lt() {
            if self.ts_is_lt() {
                self.ts_skip_type_parameters()?;
            }
            self.ts_skip_type_param_list_tuple()?;
            return self.ts_skip_return_type();
        }
        // Construct signature: new <T>(...): R
        if self.ty == TT::New {
            let is_ctor_sig = self.ts_peek(|p| {
                p.next(false)?;
                Ok(p.ty == TT::ParenL || p.ts_is_lt())
            })?;
            if is_ctor_sig {
                self.next(false)?;
                if self.ts_is_lt() {
                    self.ts_skip_type_parameters()?;
                }
                self.ts_skip_type_param_list_tuple()?;
                return self.ts_skip_return_type();
            }
        }
        // `readonly`, and `get`/`set` accessors.
        if self.is_contextual("readonly") && self.ts_is_type_member_modifier()? {
            self.next(false)?;
        }
        if (self.is_contextual("get") || self.is_contextual("set")) && self.ts_is_type_member_modifier()? {
            self.next(false)?;
        }
        // Index signature `[k: string]: V`, or a computed property `[expr]: V`.
        if self.eat(TT::BracketL)? {
            let is_index = self.ts_peek(|p| {
                if !p.ts_is_ident_or_keyword() {
                    return Ok(false);
                }
                p.next(false)?;
                Ok(p.ty == TT::Colon)
            })?;
            if is_index {
                self.next(false)?;
                self.expect(TT::Colon)?;
                self.ts_skip_type(true)?;
                self.expect(TT::BracketR)?;
                return self.ts_skip_type_annotation();
            }
            self.parse_expression(InFor::No, None)?;
            self.expect(TT::BracketR)?;
        } else if self.ty == TT::String || self.ty == TT::Num || self.ts_is_ident_or_keyword() {
            self.next(false)?;
        } else {
            return Err(self.unexpected());
        }
        self.eat(TT::Question)?;
        if self.ts_is_lt() || self.ty == TT::ParenL {
            if self.ts_is_lt() {
                self.ts_skip_type_parameters()?;
            }
            self.ts_skip_type_param_list_tuple()?;
            self.ts_skip_return_type()
        } else {
            self.ts_skip_type_annotation()
        }
    }

    fn ts_is_type_member_modifier(&mut self) -> R<bool> {
        self.ts_peek(|p| {
            p.next(false)?;
            Ok(!matches!(p.ty, TT::Colon | TT::Question | TT::ParenL | TT::Semi | TT::Comma | TT::BraceR)
                && !p.ts_is_lt())
        })
    }

    pub(super) fn ts_skip_type_parameters(&mut self) -> R<()> {
        if !self.ts_is_lt() {
            return Err(self.unexpected());
        }
        self.next(false)?;
        if self.ts_is_gt() {
            // An empty `<>` is invalid.
            return Err(self.unexpected());
        }
        while !self.ts_eat_gt()? {
            // Modifiers: `const`, `in`, `out`. In `<out extends T>`, `out` is the parameter's name.
            while (self.ty == TT::Const || self.ty == TT::In || self.is_contextual("out"))
                && self.ts_peek(|p| {
                    p.next(false)?;
                    Ok(p.ts_is_ident_or_keyword() && p.ty != TT::Extends)
                })?
            {
                self.next(false)?;
            }
            if !self.ts_is_ident_or_keyword() {
                return Err(self.unexpected());
            }
            self.next(false)?;
            if self.eat(TT::Extends)? {
                self.ts_skip_type(true)?;
            }
            if self.eat(TT::Eq)? {
                self.ts_skip_type(true)?;
            }
            if !self.eat(TT::Comma)? {
                self.ts_expect_gt()?;
                break;
            }
        }
        Ok(())
    }

    pub(super) fn ts_skip_type_arguments(&mut self) -> R<()> {
        if !self.ts_is_lt() {
            return Err(self.unexpected());
        }
        self.next(false)?;
        if self.ts_is_gt() {
            return Err(self.unexpected());
        }
        while !self.ts_eat_gt()? {
            self.ts_skip_type(true)?;
            if !self.eat(TT::Comma)? {
                self.ts_expect_gt()?;
                break;
            }
        }
        Ok(())
    }

    /// Skips a bracketed token run starting with `open`, whose brackets must each close with their own kind.
    fn ts_skip_balanced(&mut self, open: TT) -> R<()> {
        if self.ty != open {
            return Err(self.unexpected());
        }
        let mut closers: Vec<TT> = Vec::new();
        loop {
            if let Some(close) = closing_bracket(self.ty) {
                closers.push(close);
            } else if self.ty == TT::Eof {
                return Err(self.unexpected());
            } else if matches!(self.ty, TT::BraceR | TT::BracketR | TT::ParenR) && closers.pop() != Some(self.ty) {
                return Err(self.unexpected());
            }
            self.next(false)?;
            if closers.is_empty() {
                return Ok(());
            }
        }
    }

    // ## Statements

    /// The plugin's `parseStatement` before acorn's: a decorator, `enum`, a nested `import`/`export`, and the
    /// declarations it erases. `None` hands the statement to acorn's parser.
    pub(super) fn ts_parse_statement(&mut self, has_context: bool, top_level: bool) -> R<Option<Stmt>> {
        // Decorators at statement position (`@dec class A {}`, `@dec export class A {}`)
        if self.ty == TT::At {
            return Err(self.ts_unsupported(DECORATOR, None));
        }
        // `const enum`
        if self.ty == TT::Const && self.ts_is_const_enum()? {
            if self.ts.in_ambient {
                self.next(false)?;
                return self.ts_skip_enum().map(Some);
            }
            return Err(self.ts_unsupported(ENUM, None));
        }
        // `enum`
        if self.is_contextual("enum") {
            if self.ts.in_ambient {
                return self.ts_skip_enum().map(Some);
            }
            return Err(self.ts_unsupported(ENUM, None));
        }
        // Erased declarations can't stand in for a statement, and tsc only allows imports and exports at the top level.
        if !top_level && (self.ty == TT::Export || (self.ty == TT::Import && self.ts_is_import_declaration()?)) {
            return Err(self.raise(self.start, "'import' and 'export' may only appear at the top level"));
        }
        if self.ty == TT::Name && !self.contains_esc {
            let word = self.word_value().unwrap_or_default().to_string();
            let word = word.as_str();
            match word {
                "interface" if self.ts_is_interface_declaration()? => {
                    if has_context {
                        return Err(self.unexpected());
                    }
                    return self.ts_skip_interface().map(Some);
                }
                "type" if self.ts_is_type_alias_declaration()? => {
                    if has_context {
                        return Err(self.unexpected());
                    }
                    return self.ts_skip_type_alias().map(Some);
                }
                "declare" if self.ts_is_declare_statement()? => {
                    if has_context {
                        return Err(self.unexpected());
                    }
                    return self.ts_skip_declare().map(Some);
                }
                "abstract" if self.ts_is_abstract_class()? => {
                    if has_context {
                        return Err(self.unexpected());
                    }
                    let at = (self.start, self.start_loc);
                    self.next(false)?; // `abstract`
                    return Ok(Some(Stmt::Class(self.parse_class_at(true, false, Some(at))?)));
                }
                "namespace" | "module" if self.ts_is_namespace_declaration()? => {
                    if has_context {
                        return Err(self.unexpected());
                    }
                    let ambient = self.ts.in_ambient;
                    return self.ts_parse_namespace(ambient).map(Some);
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// At `const`: whether `enum` follows on the same line.
    fn ts_is_const_enum(&mut self) -> R<bool> {
        self.ts_peek(|p| {
            p.next(false)?;
            Ok(!p.ts_has_line_break_before() && p.is_contextual("enum"))
        })
    }

    fn ts_is_import_declaration(&mut self) -> R<bool> {
        self.ts_peek(|p| {
            p.next(false)?;
            Ok(p.ty != TT::ParenL && p.ty != TT::Dot)
        })
    }

    fn ts_is_interface_declaration(&mut self) -> R<bool> {
        self.ts_peek(|p| {
            p.next(false)?;
            if p.ts_has_line_break_before() || p.ty != TT::Name {
                return Ok(false);
            }
            p.next(false)?;
            Ok(p.ty == TT::BraceL || p.ty == TT::Extends || p.ts_is_lt())
        })
    }

    fn ts_skip_interface(&mut self) -> R<Stmt> {
        self.next(false)?; // `interface`
        self.next(false)?; // its name
        if self.ts_is_lt() {
            self.ts_skip_type_parameters()?;
        }
        if self.eat(TT::Extends)? {
            loop {
                self.ts_skip_qualified_name()?;
                if self.ts_is_lt() {
                    self.ts_skip_type_arguments()?;
                }
                if !self.eat(TT::Comma)? {
                    break;
                }
            }
        }
        self.ts_skip_object_or_mapped_type()?;
        Ok(self.ts_erased())
    }

    fn ts_is_type_alias_declaration(&mut self) -> R<bool> {
        self.ts_peek(|p| {
            p.next(false)?;
            if p.ts_has_line_break_before() || p.ty != TT::Name {
                return Ok(false);
            }
            p.next(false)?;
            Ok(p.ty == TT::Eq || p.ts_is_lt())
        })
    }

    fn ts_skip_type_alias(&mut self) -> R<Stmt> {
        self.next(false)?; // `type`
        self.next(false)?; // its name
        if self.ts_is_lt() {
            self.ts_skip_type_parameters()?;
        }
        self.expect(TT::Eq)?;
        self.ts_skip_type(true)?;
        self.semicolon()?;
        Ok(self.ts_erased())
    }

    fn ts_is_declare_statement(&mut self) -> R<bool> {
        self.ts_peek(|p| {
            p.next(false)?;
            if p.ts_has_line_break_before() {
                return Ok(false);
            }
            let name =
                if p.ty == TT::Name { p.word_value().map(str::to_string) } else { p.ty.keyword().map(str::to_string) };
            let Some(name) = name.filter(|n| TYPE_DECLARATION_STARTERS.contains(&n.as_str())) else { return Ok(false) };
            match name.as_str() {
                "async" => {
                    p.next(false)?;
                    Ok(!p.ts_has_line_break_before() && p.ty == TT::Function)
                }
                "abstract" => {
                    p.next(false)?;
                    Ok(!p.ts_has_line_break_before() && p.ty == TT::Class)
                }
                "global" => {
                    p.next(false)?;
                    Ok(p.ty == TT::BraceL)
                }
                _ => Ok(true),
            }
        })
    }

    fn ts_skip_declare(&mut self) -> R<Stmt> {
        self.next(false)?; // `declare`
        let outer = self.ts.in_ambient;
        self.ts.in_ambient = true;
        let result = self.ts_skip_declare_inner();
        self.ts.in_ambient = outer;
        result
    }

    fn ts_skip_declare_inner(&mut self) -> R<Stmt> {
        if self.ty == TT::Const {
            if self.ts_is_const_enum()? {
                self.next(false)?;
                return self.ts_skip_enum();
            }
            return self.ts_skip_ambient_var();
        }
        if self.ty == TT::Var || self.is_contextual("let") {
            return self.ts_skip_ambient_var();
        }
        if self.is_contextual("enum") {
            return self.ts_skip_enum();
        }
        if self.ty == TT::Function {
            return self.ts_skip_ambient_function();
        }
        if self.is_contextual("async") {
            self.next(false)?;
            return self.ts_skip_ambient_function();
        }
        if self.is_contextual("abstract") {
            self.next(false)?;
            return self.ts_skip_ambient_class();
        }
        if self.ty == TT::Class {
            return self.ts_skip_ambient_class();
        }
        if self.is_contextual("interface") {
            return self.ts_skip_interface();
        }
        if self.is_contextual("type") {
            return self.ts_skip_type_alias();
        }
        if self.is_contextual("global") {
            self.next(false)?;
            self.ts_skip_balanced(TT::BraceL)?;
            return Ok(self.ts_erased());
        }
        if self.is_contextual("namespace") || self.is_contextual("module") {
            return self.ts_parse_namespace(true);
        }
        Err(self.unexpected())
    }

    fn ts_skip_ambient_var(&mut self) -> R<Stmt> {
        self.next(false)?; // `const`, `let` or `var`
        loop {
            self.ts_skip_ambient_pattern()?;
            if self.ty == TT::Prefix && self.op_is("!") {
                self.next(false)?;
            }
            self.ts_skip_type_annotation()?;
            if self.eat(TT::Eq)? {
                self.parse_maybe_assign(InFor::No, None)?;
            }
            if !self.eat(TT::Comma)? {
                break;
            }
        }
        self.semicolon()?;
        Ok(self.ts_erased())
    }

    fn ts_skip_ambient_pattern(&mut self) -> R<()> {
        if self.ty == TT::BraceL || self.ty == TT::BracketL {
            return self.ts_skip_balanced(self.ty);
        }
        if !self.ts_is_ident_or_keyword() {
            return Err(self.unexpected());
        }
        self.next(false)
    }

    fn ts_skip_ambient_function(&mut self) -> R<Stmt> {
        self.expect(TT::Function)?;
        self.eat(TT::Star)?;
        if self.ts_is_ident_or_keyword() {
            self.next(false)?;
        }
        if self.ts_is_lt() {
            self.ts_skip_type_parameters()?;
        }
        self.ts_skip_ambient_params()?;
        self.ts_skip_return_type()?;
        self.semicolon()?;
        Ok(self.ts_erased())
    }

    fn ts_skip_ambient_params(&mut self) -> R<()> {
        self.expect(TT::ParenL)?;
        while self.ty != TT::ParenR {
            if self.eat(TT::Ellipsis)? {
                self.ts_skip_ambient_pattern()?;
                self.ts_skip_type_annotation()?;
                self.eat(TT::Comma)?;
                break;
            }
            // Modifiers in ambient constructor signatures.
            while self.ty == TT::Name && self.word_value().is_some_and(|w| PARAM_MODIFIERS.contains(&w)) {
                let is_mod = self.ts_peek(|p| {
                    p.next(false)?;
                    Ok(!matches!(p.ty, TT::Colon | TT::Question | TT::Comma | TT::ParenR | TT::Eq))
                })?;
                if !is_mod {
                    break;
                }
                self.next(false)?;
            }
            self.ts_skip_ambient_pattern()?;
            self.eat(TT::Question)?;
            self.ts_skip_type_annotation()?;
            if self.eat(TT::Eq)? {
                self.parse_maybe_assign(InFor::No, None)?;
            }
            if !self.eat(TT::Comma)? {
                break;
            }
        }
        self.expect(TT::ParenR)
    }

    fn ts_skip_ambient_class(&mut self) -> R<Stmt> {
        self.expect(TT::Class)?;
        if self.ts_is_ident_or_keyword() {
            self.next(false)?;
        }
        if self.ts_is_lt() {
            self.ts_skip_type_parameters()?;
        }
        if self.eat(TT::Extends)? {
            self.parse_expr_subscripts(None, InFor::No)?;
            if self.ts_is_lt() {
                self.ts_skip_type_arguments()?;
            }
        }
        self.ts_skip_implements()?;
        self.ts_skip_balanced(TT::BraceL)?;
        Ok(self.ts_erased())
    }

    /// `implements A, B<T>`, if there.
    pub(super) fn ts_skip_implements(&mut self) -> R<()> {
        if self.eat_contextual("implements")? {
            loop {
                self.ts_skip_qualified_name()?;
                if self.ts_is_lt() {
                    self.ts_skip_type_arguments()?;
                }
                if !self.eat(TT::Comma)? {
                    break;
                }
            }
        }
        Ok(())
    }

    fn ts_skip_enum(&mut self) -> R<Stmt> {
        if !self.eat_contextual("enum")? {
            return Err(self.unexpected());
        }
        if !self.ts_is_ident_or_keyword() {
            return Err(self.unexpected());
        }
        self.next(false)?;
        self.ts_skip_balanced(TT::BraceL)?;
        Ok(self.ts_erased())
    }

    pub(super) fn ts_is_abstract_class(&mut self) -> R<bool> {
        self.ts_peek(|p| {
            p.next(false)?;
            Ok(!p.ts_has_line_break_before() && p.ty == TT::Class)
        })
    }

    fn ts_is_namespace_declaration(&mut self) -> R<bool> {
        self.ts_peek(|p| {
            let is_module = p.word_value() == Some("module");
            p.next(false)?;
            if p.ts_has_line_break_before() {
                return Ok(false);
            }
            if is_module && p.ty == TT::String {
                p.next(false)?;
                return Ok(p.ty == TT::BraceL || p.ty == TT::Semi || p.can_insert_semicolon());
            }
            if p.ty != TT::Name {
                return Ok(false);
            }
            p.next(false)?;
            while p.eat(TT::Dot)? {
                if !p.ts_is_ident_or_keyword() {
                    return Ok(false);
                }
                p.next(false)?;
            }
            Ok(p.ty == TT::BraceL)
        })
    }

    fn ts_parse_namespace(&mut self, ambient: bool) -> R<Stmt> {
        let at = Some((self.start, self.start_loc));
        self.next(false)?; // `namespace` or `module`
        if self.ty == TT::String {
            // An ambient module: `declare module "foo" { ... }` or `declare module "foo";`
            if !ambient {
                return Err(self.ts_unsupported(NAMESPACE, at));
            }
            self.next(false)?;
            if self.ty == TT::BraceL {
                self.ts_skip_balanced(TT::BraceL)?;
            } else {
                self.semicolon()?;
            }
            return Ok(self.ts_erased());
        }
        self.ts_skip_qualified_name()?;
        if ambient {
            self.ts_skip_balanced(TT::BraceL)?;
            return Ok(self.ts_erased());
        }
        // A namespace that is not ambient is allowed only when every statement in its body is type-only.
        self.expect(TT::BraceL)?;
        while !self.eat(TT::BraceR)? {
            if self.eat(TT::Semi)? {
                continue;
            }
            if !self.ts_skip_type_only_namespace_member()? {
                return Err(self.ts_unsupported(NAMESPACE, at));
            }
        }
        Ok(self.ts_erased())
    }

    fn ts_skip_type_only_namespace_member(&mut self) -> R<bool> {
        if self.ty == TT::Import {
            let is_import_type = self.ts_peek(|p| {
                p.next(false)?;
                Ok(p.is_contextual("type"))
            })?;
            if !is_import_type {
                return Ok(false);
            }
            let (start, start_loc) = (self.start, self.start_loc);
            let stmt = self.ts_parse_import(start, start_loc)?;
            return Ok(is_erased(&stmt));
        }
        let exported = self.eat(TT::Export)?;
        // `export { type A, type B as C } [from ...]`
        if exported && self.ty == TT::BraceL {
            let only_types = self.ts_try(|p| {
                p.expect(TT::BraceL)?;
                let mut count = 0;
                while !p.eat(TT::BraceR)? {
                    if !p.ts_is_type_specifier()? {
                        return Err(p.unexpected());
                    }
                    p.next(false)?;
                    p.parse_module_export_name()?;
                    if p.eat_contextual("as")? {
                        p.parse_module_export_name()?;
                    }
                    count += 1;
                    if !p.eat(TT::Comma)? {
                        p.expect(TT::BraceR)?;
                        break;
                    }
                }
                if count == 0 {
                    return Err(p.unexpected());
                }
                if p.eat_contextual("from")? {
                    if p.ty != TT::String {
                        return Err(p.unexpected());
                    }
                    p.next(false)?;
                }
                p.semicolon()
            })?;
            return Ok(only_types.is_some());
        }
        if self.ty != TT::Name || self.contains_esc {
            return Ok(false);
        }
        let word = self.word_value().unwrap_or_default().to_string();
        let word = word.as_str();
        if word == "interface" && self.ts_is_interface_declaration()? {
            self.ts_skip_interface()?;
            return Ok(true);
        }
        if word == "type" {
            if self.ts_is_type_alias_declaration()? {
                self.ts_skip_type_alias()?;
                return Ok(true);
            }
            // `export type { ... } [from ...]` or `export type * ...`
            if exported && self.ts_is_export_type_list()? {
                self.ts_skip_export_type()?;
                return Ok(true);
            }
        }
        if word == "declare" && self.ts_is_declare_statement()? {
            self.ts_skip_declare()?;
            return Ok(true);
        }
        // A nested namespace is type-only when all of its members are.
        if (word == "namespace" || word == "module") && self.ts_is_namespace_declaration()? {
            return self.ts_try_type_only_nested_namespace();
        }
        Ok(false)
    }

    fn ts_try_type_only_nested_namespace(&mut self) -> R<bool> {
        self.next(false)?; // `namespace` or `module`
        self.ts_skip_qualified_name()?;
        self.expect(TT::BraceL)?;
        while !self.eat(TT::BraceR)? {
            if self.eat(TT::Semi)? {
                continue;
            }
            if !self.ts_skip_type_only_namespace_member()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// At `type`: whether `{` or `*` follows.
    fn ts_is_export_type_list(&mut self) -> R<bool> {
        self.ts_peek(|p| {
            p.next(false)?;
            Ok(p.ty == TT::BraceL || p.ty == TT::Star)
        })
    }

    // ## Imports and exports

    /// The plugin's `parseImport`, which replaces acorn's: `import type`, type-only specifiers (an import of nothing
    /// else is erased), and the refusal of `import x = ...`.
    pub(super) fn ts_parse_import(&mut self, start: usize, start_loc: Pos) -> R<Stmt> {
        let at = Some((self.start, self.start_loc));
        self.next(false)?; // `import`
        // `import "mod"`
        if self.ty == TT::String {
            let source = self.parse_literal()?;
            let attributes = self.parse_with_clause()?;
            self.semicolon()?;
            return Ok(Stmt::Import(std::rc::Rc::new(ast::ImportDecl {
                specifiers: Vec::new(),
                source,
                attributes,
                loc: self.finish_loc(start, start_loc),
            })));
        }
        // `import type ...`
        if self.is_contextual("type") {
            #[derive(PartialEq)]
            enum Kind {
                DefaultEq,
                ImportType,
                DefaultNamedType,
                ImportTypeEq,
            }
            let saved = self.token_state();
            let kind = (|| -> R<Kind> {
                self.next(false)?;
                if self.ty == TT::Eq {
                    return Ok(Kind::DefaultEq);
                }
                if self.word_is("from") {
                    // `import type from "m"` imports a default named `type`; `import type from from "m"` a type
                    // named `from`.
                    self.next(false)?;
                    return Ok(if self.is_contextual("from") { Kind::ImportType } else { Kind::DefaultNamedType });
                }
                if self.ty == TT::Comma {
                    return Ok(Kind::DefaultNamedType);
                }
                if self.ty == TT::BraceL || self.ty == TT::Star {
                    return Ok(Kind::ImportType);
                }
                if self.ty == TT::Name {
                    self.next(false)?;
                    return Ok(if self.ty == TT::Eq { Kind::ImportTypeEq } else { Kind::ImportType });
                }
                Ok(Kind::DefaultNamedType)
            })();
            self.restore_tokens(saved);
            let kind = kind?;
            if kind == Kind::ImportTypeEq {
                return Err(self.ts_unsupported(IMPORT_EQUALS, at));
            }
            if kind == Kind::ImportType {
                self.next(false)?; // `type`
                self.ts_skip_type_only_import_specifiers()?;
                if !self.eat_contextual("from")? {
                    return Err(self.unexpected());
                }
                if self.ty != TT::String {
                    return Err(self.unexpected());
                }
                self.next(false)?;
                self.parse_with_clause()?;
                self.semicolon()?;
                return Ok(self.ts_erased());
            }
        }
        // `import x = require("...")` or `import x = A.B`
        if self.ty == TT::Name {
            let is_import_equals = self.ts_peek(|p| {
                p.next(false)?;
                Ok(p.ty == TT::Eq)
            })?;
            if is_import_equals {
                return Err(self.ts_unsupported(IMPORT_EQUALS, at));
            }
        }
        let mut had_type_specifier = false;
        let mut specifiers = Vec::new();
        if self.ty == TT::Name {
            specifiers.push(self.parse_import_default_specifier()?);
            if self.eat(TT::Comma)? {
                if self.ty == TT::Star {
                    specifiers.push(self.parse_import_namespace_specifier()?);
                } else {
                    had_type_specifier = self.ts_parse_named_import_specifiers(&mut specifiers)?;
                }
            }
        } else if self.ty == TT::Star {
            specifiers.push(self.parse_import_namespace_specifier()?);
        } else {
            had_type_specifier = self.ts_parse_named_import_specifiers(&mut specifiers)?;
        }
        if !self.eat_contextual("from")? {
            return Err(self.unexpected());
        }
        if self.ty != TT::String {
            return Err(self.unexpected());
        }
        let source = self.parse_literal()?;
        let attributes = self.parse_with_clause()?;
        self.semicolon()?;
        // `import { type Foo } from "mod"`: every specifier was type-only, so the whole import is erased.
        if had_type_specifier && specifiers.is_empty() {
            return Ok(self.ts_erased());
        }
        Ok(Stmt::Import(std::rc::Rc::new(ast::ImportDecl {
            specifiers,
            source,
            attributes,
            loc: self.finish_loc(start, start_loc),
        })))
    }

    fn ts_skip_type_only_import_specifiers(&mut self) -> R<()> {
        if self.ty == TT::Name {
            self.next(false)?;
            if !self.eat(TT::Comma)? {
                return Ok(());
            }
        }
        if self.eat(TT::Star)? {
            if !self.eat_contextual("as")? {
                return Err(self.unexpected());
            }
            self.parse_ident(false)?;
            return Ok(());
        }
        self.expect(TT::BraceL)?;
        while !self.eat(TT::BraceR)? {
            self.parse_module_export_name()?;
            if self.eat_contextual("as")? {
                self.parse_ident(false)?;
            }
            if !self.eat(TT::Comma)? {
                self.expect(TT::BraceR)?;
                break;
            }
        }
        Ok(())
    }

    /// An inline `type Foo` or `type Foo as Bar`, read as tsc does around a name `as`: `{ type }`, `{ type as x }` and
    /// `{ type as as }` name the value `type`, while `{ type as }` and `{ type as as x }` name the type `as`.
    fn ts_is_type_specifier(&mut self) -> R<bool> {
        if !self.is_contextual("type") {
            return Ok(false);
        }
        self.ts_peek(|p| {
            p.next(false)?;
            if p.ty == TT::Comma || p.ty == TT::BraceR {
                return Ok(false);
            }
            if p.is_contextual("as") {
                p.next(false)?;
                if p.ty == TT::Comma || p.ty == TT::BraceR {
                    return Ok(true);
                }
                if !p.is_contextual("as") {
                    return Ok(false);
                }
                p.next(false)?;
                return Ok(p.ts_is_ident_or_keyword() || p.ty == TT::String);
            }
            Ok(true)
        })
    }

    /// `{ a, type B, c as d }`: the value specifiers into `out`; whether there was a type specifier.
    fn ts_parse_named_import_specifiers(&mut self, out: &mut Vec<ast::ImportSpec>) -> R<bool> {
        let mut had_type = false;
        self.expect(TT::BraceL)?;
        let mut first = true;
        while !self.eat(TT::BraceR)? {
            if !first {
                self.expect(TT::Comma)?;
                if self.after_trailing_comma(TT::BraceR, false)? {
                    break;
                }
            } else {
                first = false;
            }
            if self.ts_is_type_specifier()? {
                had_type = true;
                self.next(false)?; // `type`
                self.parse_module_export_name()?;
                if self.eat_contextual("as")? {
                    self.parse_ident(false)?;
                }
            } else {
                out.push(self.parse_import_specifier()?);
            }
        }
        Ok(had_type)
    }

    /// The plugin's `parseExport`, with the parser at `export`: the TypeScript forms after it, or `None` with the
    /// parser put back at `export` for acorn's `parseExport`.
    pub(super) fn ts_parse_export(&mut self, start: usize, start_loc: Pos, top_level: bool) -> R<Option<Stmt>> {
        let at = Some((self.start, self.start_loc));
        let saved = self.ts_save();
        self.next(false)?;
        if self.ty == TT::Eq {
            return Err(self.ts_unsupported(EXPORT_ASSIGNMENT, at));
        }
        if self.ty == TT::At {
            return Err(self.ts_unsupported(DECORATOR, None));
        }
        if self.is_contextual("enum") {
            return Err(self.ts_unsupported(ENUM, None));
        }
        if self.ty == TT::Const && self.ts_is_const_enum()? {
            return Err(self.ts_unsupported(ENUM, None));
        }
        if self.ty == TT::Function || self.is_async_function() {
            // `export [async] function f(...): R;` overloads are erased.
            let declaration = self.parse_statement(None, false)?;
            if is_erased(&declaration) {
                return Ok(Some(declaration));
            }
        } else if self.ty == TT::Name && !self.contains_esc {
            let word = self.word_value().unwrap_or_default().to_string();
            let word = word.as_str();
            if word == "interface" && self.ts_is_interface_declaration()? {
                return self.ts_skip_interface().map(Some);
            }
            if word == "type" {
                if self.ts_is_type_alias_declaration()? {
                    return self.ts_skip_type_alias().map(Some);
                }
                if self.ts_is_export_type_list()? {
                    return self.ts_skip_export_type().map(Some);
                }
            }
            if word == "declare" && self.ts_is_declare_statement()? {
                return self.ts_skip_declare().map(Some);
            }
            if (word == "namespace" || word == "module") && self.ts_is_namespace_declaration()? {
                let ambient = self.ts.in_ambient;
                return self.ts_parse_namespace(ambient).map(Some);
            }
            // `export as namespace Foo`
            if word == "as"
                && self.ts_peek(|p| {
                    p.next(false)?;
                    Ok(p.is_contextual("namespace"))
                })?
            {
                self.next(false)?; // `as`
                self.next(false)?; // `namespace`
                self.parse_ident(false)?;
                self.semicolon()?;
                return Ok(Some(self.ts_erased()));
            }
        } else if self.ty == TT::BraceL
            && let Some(named) = self.ts_parse_export_type_specifiers(start, start_loc, top_level)?
        {
            return Ok(Some(named));
        }
        self.ts_restore(saved);
        Ok(None)
    }

    /// `export { type A, B } [from ...]` with a type specifier: erased when every specifier is a type, else the value
    /// specifiers' export. `None` without type specifiers, which acorn's `parseExport` then reads.
    fn ts_parse_export_type_specifiers(&mut self, start: usize, start_loc: Pos, top_level: bool) -> R<Option<Stmt>> {
        let mut specifiers = Vec::new();
        let mut had_type = false;
        self.expect(TT::BraceL)?;
        let mut first = true;
        while !self.eat(TT::BraceR)? {
            if !first {
                self.expect(TT::Comma)?;
                if self.after_trailing_comma(TT::BraceR, false)? {
                    break;
                }
            } else {
                first = false;
            }
            if self.ts_is_type_specifier()? {
                had_type = true;
                self.next(false)?;
                self.parse_module_export_name()?;
                if self.eat_contextual("as")? {
                    self.parse_module_export_name()?;
                }
            } else {
                // Not checked against the exports yet: without a type specifier, acorn parses this list again.
                let (spec_start, spec_start_loc) = (self.start, self.start_loc);
                let local = self.parse_module_export_name()?;
                let exported =
                    if self.eat_contextual("as")? { self.parse_module_export_name()? } else { local.clone() };
                specifiers.push(ExportSpec { local, exported, loc: self.finish_loc(spec_start, spec_start_loc) });
            }
        }
        if !had_type {
            return Ok(None);
        }
        if specifiers.is_empty() {
            if self.eat_contextual("from")? {
                if self.ty != TT::String {
                    return Err(self.unexpected());
                }
                self.next(false)?;
                self.parse_with_clause()?;
            }
            self.semicolon()?;
            return Ok(Some(self.ts_erased()));
        }
        for spec in &specifiers {
            self.check_export(top_level, &spec.exported.name(), spec.exported.loc().start as usize)?;
        }
        let (source, attributes) = if self.eat_contextual("from")? {
            if self.ty != TT::String {
                return Err(self.unexpected());
            }
            let source = self.parse_literal()?;
            (Some(source), self.parse_with_clause()?)
        } else {
            for spec in &specifiers {
                match &spec.local {
                    ModuleName::Ident(id) => self.check_unreserved(id)?,
                    ModuleName::Str { loc, .. } => {
                        return Err(self.raise(
                            loc.start as usize,
                            "A string literal cannot be used as an exported binding without `from`.",
                        ));
                    }
                }
            }
            (None, Vec::new())
        };
        self.semicolon()?;
        let loc = self.finish_loc(start, start_loc);
        Ok(Some(Stmt::Export(Box::new(ExportDecl::Named { declaration: None, specifiers, source, attributes, loc }))))
    }

    fn ts_skip_export_type(&mut self) -> R<Stmt> {
        self.next(false)?; // `type`
        if self.eat(TT::Star)? {
            if self.eat_contextual("as")? {
                self.parse_module_export_name()?;
            }
            if !self.eat_contextual("from")? {
                return Err(self.unexpected());
            }
            if self.ty != TT::String {
                return Err(self.unexpected());
            }
            self.next(false)?;
            self.parse_with_clause()?;
            self.semicolon()?;
            return Ok(self.ts_erased());
        }
        self.expect(TT::BraceL)?;
        let mut first = true;
        while !self.eat(TT::BraceR)? {
            if !first {
                self.expect(TT::Comma)?;
                if self.after_trailing_comma(TT::BraceR, false)? {
                    break;
                }
            } else {
                first = false;
            }
            self.parse_module_export_name()?;
            if self.eat_contextual("as")? {
                self.parse_module_export_name()?;
            }
        }
        if self.eat_contextual("from")? {
            if self.ty != TT::String {
                return Err(self.unexpected());
            }
            self.next(false)?;
            self.parse_with_clause()?;
        }
        self.semicolon()?;
        Ok(self.ts_erased())
    }

    // ## Parameters

    /// `tsParseParamList`: a parameter list after its `(`, with optional markers, annotations, a leading `this`
    /// parameter (erased), and, in a constructor, the refusal of parameter properties.
    pub(super) fn ts_parse_param_list(&mut self, in_constructor: bool) -> R<Vec<ast::Pat>> {
        let mut elts = Vec::new();
        let mut index = 0;
        while !self.eat(TT::ParenR)? {
            if index > 0 {
                self.expect(TT::Comma)?;
            }
            index += 1;
            if self.after_trailing_comma(TT::ParenR, false)? {
                break;
            }
            if self.ty == TT::At {
                return Err(self.ts_unsupported(DECORATOR, None));
            }
            // An explicit `this` parameter (first only) is erased.
            if index == 1 && self.ty == TT::This {
                self.next(false)?;
                self.eat(TT::Question)?;
                self.ts_skip_type_annotation()?;
                continue;
            }
            if in_constructor
                && self.ty == TT::Name
                && !self.contains_esc
                && self.word_value().is_some_and(|w| PARAM_MODIFIERS.contains(&w))
                && self.ts_peek(|p| {
                    p.next(false)?;
                    Ok(!matches!(p.ty, TT::Colon | TT::Question | TT::Comma | TT::ParenR | TT::Eq))
                })?
            {
                return Err(self.ts_unsupported(PARAMETER_PROPERTY, None));
            }
            if self.ty == TT::Ellipsis {
                let rest = self.parse_rest_binding()?;
                self.eat(TT::Question)?;
                self.ts_skip_type_annotation()?;
                elts.push(rest);
                if self.ty == TT::Comma {
                    return Err(self.raise(self.start, "Comma is not permitted after the rest element"));
                }
                self.expect(TT::ParenR)?;
                break;
            }
            let (start, start_loc) = (self.start, self.start_loc);
            let atom = self.parse_binding_atom()?;
            self.eat(TT::Question)?;
            self.ts_skip_type_annotation()?;
            elts.push(self.parse_maybe_default(start, start_loc, Some(atom))?);
        }
        Ok(elts)
    }

    // ## Classes

    /// The plugin's `parseClassElement`: member modifiers in any order, index signatures, optional and definite
    /// members, and abstract, declared and overload members (erased: `None`).
    pub(super) fn ts_parse_class_element(
        &mut self,
        constructor_allows_super: bool,
    ) -> R<Option<super::node::ClassElement>> {
        use super::node::ClassElement;
        if self.eat(TT::Semi)? {
            return Ok(None);
        }
        // A decorator on a class element.
        if self.ty == TT::At {
            return Err(self.ts_unsupported(DECORATOR, None));
        }
        let (start, start_loc) = (self.start, self.start_loc);
        let mut key_name: Option<&'static str> = None;
        let mut is_generator = false;
        let mut is_async = false;
        let mut kind: &'static str = "method";
        let mut is_static = false;
        let mut is_abstract = false;
        let mut is_declare = false;
        // Leading member modifiers, in any order.
        while self.ty == TT::Name
            && !self.contains_esc
            && let Some(word) = self.word_value().and_then(|w| CLASS_MODIFIERS.iter().copied().find(|m| *m == w))
        {
            if word == "static"
                && self.ts_peek(|p| {
                    p.next(false)?;
                    Ok(p.ty == TT::BraceL)
                })?
            {
                self.next(false)?; // `static`
                self.next(false)?; // `{`
                self.parse_class_static_block()?;
                let loc = self.finish_loc(start, start_loc);
                return Ok(Some(ClassElement {
                    is_method: false,
                    kind: "",
                    is_static: true,
                    start,
                    key: None,
                    method: None,
                    field: None,
                    loc,
                }));
            }
            let disallow_newline = matches!(word, "abstract" | "declare" | "override");
            let is_mod = self.ts_peek(|p| {
                p.next(false)?;
                if disallow_newline && p.ts_has_line_break_before() {
                    return Ok(false);
                }
                Ok(!is_member_name_follow_not_modifier(p) && (p.is_class_element_name_start() || p.ty == TT::Star))
            })?;
            if !is_mod {
                break;
            }
            match word {
                "static" => is_static = true,
                "abstract" => is_abstract = true,
                "declare" => is_declare = true,
                _ => {}
            }
            self.next(false)?;
        }
        // An index signature: `[key: string]: unknown;`
        if self.ty == TT::BracketL {
            let is_index_sig = self.ts_peek(|p| {
                p.next(false)?;
                if !p.ts_is_ident_or_keyword() {
                    return Ok(false);
                }
                p.next(false)?;
                Ok(p.ty == TT::Colon)
            })?;
            if is_index_sig {
                self.next(false)?; // `[`
                self.next(false)?; // the key
                self.expect(TT::Colon)?;
                self.ts_skip_type(true)?;
                self.expect(TT::BracketR)?;
                self.ts_skip_type_annotation()?;
                self.semicolon()?;
                return Ok(None);
            }
        }
        if self.eat_contextual("async")? {
            if (self.is_class_element_name_start() || self.ty == TT::Star) && !self.can_insert_semicolon() {
                is_async = true;
            } else {
                key_name = Some("async");
            }
        }
        if key_name.is_none() && self.eat(TT::Star)? {
            is_generator = true;
        }
        if key_name.is_none() && !is_async && !is_generator {
            let last_value = match self.word_value() {
                Some("get") => "get",
                Some("set") => "set",
                _ => "",
            };
            if self.eat_contextual("get")? || self.eat_contextual("set")? {
                if !is_member_name_follow_not_modifier(self) && self.is_class_element_name_start() {
                    kind = last_value;
                } else {
                    key_name = Some(last_value);
                }
            }
        }
        let key = if let Some(name) = key_name {
            ast::PropKey::Ident(Ident {
                name: std::rc::Rc::from(name),
                loc: self.loc(self.last_tok_start, self.last_tok_start_loc, self.last_tok_end),
            })
        } else {
            self.parse_class_element_name()?
        };
        let key_start = key.loc().start as usize;
        let computed = matches!(key, ast::PropKey::Computed(_));
        // An optional `?` or a definite assignment `!`.
        let has_optional = self.eat(TT::Question)?;
        let has_definite =
            !has_optional && self.ty == TT::Prefix && self.op_is("!") && !self.ts_has_line_break_before();
        if has_definite {
            self.next(false)?;
        }
        let is_method_start =
            !has_definite && (self.ty == TT::ParenL || self.ts_is_lt() || kind != "method" || is_generator || is_async);
        if is_method_start {
            let is_constructor = !is_static && !computed && super::expression::key_is(&key, "constructor");
            let allows_direct_super = is_constructor && constructor_allows_super;
            if is_constructor && kind != "method" {
                return Err(self.raise(key_start, "Constructor can't have get/set modifier"));
            }
            let kind = if is_constructor { "constructor" } else { kind };
            // Abstract methods and overload signatures have no body: `parse_method` reads the signature and says so,
            // and the member is erased.
            let outer = (self.ts.in_constructor_params, self.ts.method_signature);
            self.ts.in_constructor_params = is_constructor;
            self.ts.method_signature = if is_abstract || is_declare { Signature::Required } else { Signature::Allowed };
            let method = self.parse_class_method(&key, kind, is_static, is_generator, is_async, allows_direct_super);
            (self.ts.in_constructor_params, self.ts.method_signature) = outer;
            let (value, signature) = method?;
            if signature {
                self.semicolon()?;
                return Ok(None);
            }
            let loc = self.finish_loc(start, start_loc);
            return Ok(Some(ClassElement {
                is_method: true,
                kind,
                is_static,
                start,
                key: Some(key),
                method: Some(value),
                field: None,
                loc,
            }));
        }
        // A field.
        self.ts_skip_type_annotation()?;
        if is_abstract || is_declare {
            if self.eat(TT::Eq)? {
                self.parse_maybe_assign(InFor::No, None)?;
            }
            self.semicolon()?;
            return Ok(None);
        }
        let field = self.parse_class_field(&key, is_static)?;
        let loc = self.finish_loc(start, start_loc);
        Ok(Some(ClassElement {
            is_method: false,
            kind: "field",
            is_static,
            start,
            key: Some(key),
            method: None,
            field,
            loc,
        }))
    }

    // ## Arrow functions

    /// `tsParseArrowAfterTypeParams`: an arrow from its parameter list on, parameters typed, with a return type.
    pub(super) fn ts_parse_arrow_after_type_params(
        &mut self,
        start: usize,
        start_loc: Pos,
        is_async: bool,
        for_init: InFor,
    ) -> R<ast::Expr> {
        let starts_consequent = Some(start) == self.ts.consequent_start;
        let (old_yield, old_await, old_await_ident) = (self.yield_pos, self.await_pos, self.await_ident_pos);
        self.yield_pos = 0;
        self.await_pos = 0;
        self.await_ident_pos = 0;
        self.expect(TT::ParenL)?;
        let params = self.ts_parse_param_list(false)?;
        let return_typed = self.ty == TT::Colon;
        self.ts_skip_return_type()?;
        if self.can_insert_semicolon() || !self.eat(TT::Arrow)? {
            return Err(self.unexpected());
        }
        self.check_yield_await_in_default_params()?;
        if is_async && self.await_ident_pos > 0 {
            return Err(self.raise(self.await_ident_pos, "Cannot use 'await' as identifier inside an async function"));
        }
        self.yield_pos = old_yield;
        self.await_pos = old_await;
        self.await_ident_pos = old_await_ident;
        let params = params.into_iter().map(super::node::ArrowParam::Pat).collect();
        let arrow = self.parse_arrow_expression(start, start_loc, params, is_async, for_init)?;
        if return_typed && starts_consequent && self.ty != TT::Colon {
            return Err(self.unexpected());
        }
        Ok(arrow)
    }

    /// `tsTryArrow`: tries a TypeScript arrow at most once per position and context, so arrows nested in the
    /// parameters or body of an attempt that fails are never parsed again by every enclosing attempt. Keyed by the
    /// current token (`(`, `<` or `async`), as `async (` tries from the `(` an arrow that starts at `async`.
    pub(super) fn ts_try_arrow(
        &mut self,
        start: usize,
        for_init: InFor,
        parse: impl FnOnce(&mut Parser) -> R<ast::Expr>,
    ) -> R<Option<ast::Expr>> {
        let key = (self.start, for_init.is_set(), Some(start) == self.ts.consequent_start);
        if self.ts.arrow_failed.contains(&key) {
            return Ok(None);
        }
        let arrow = self.ts_try(parse)?;
        if arrow.is_none() {
            self.ts.arrow_failed.insert(key);
        }
        Ok(arrow)
    }

    /// `tsIsTsArrowParen`: whether the `(` at the current token can start an arrow that needs TypeScript parsing: its
    /// `)` is followed by `: ReturnType =>`, or by `=>` with a parameter type annotation or `?` directly inside.
    /// Plain JavaScript like `((((1))))`, calls like `async(x)` and conditionals like `(a ? b : c)` are left to acorn.
    pub(super) fn ts_is_ts_arrow_paren(&mut self) -> R<bool> {
        let start = self.start;
        if !self.ts.paren_arrow.contains_key(&start) {
            self.ts_look_ahead(|p| match p.ts_scan_parens() {
                Err(PErr::Syntax(e)) if e.depth => Err(PErr::Syntax(e)),
                _ => Ok(()),
            })?;
        }
        // Undecided when the scan couldn't tokenize reliably: try the arrow (at most once, see `ts_try_arrow`).
        Ok(self.ts.paren_arrow.get(&start).copied().unwrap_or(true))
    }

    /// `tsScanParens`: scans one balanced `(...)` token run once, recording the arrow verdict for it and every `(`
    /// nested in it, so nested parentheses are each decided at once afterwards and an expression is scanned in linear
    /// time.
    fn ts_scan_parens(&mut self) -> R<()> {
        // Open brackets: the start of each `(` (`None` for `{`, `[` and `${`) and whether it holds a parameter type
        // marker.
        let mut frames: Vec<(Option<usize>, bool)> = Vec::new();
        // Whether the previous token may end a type (`x as T<U>`, `x as void`, `x as () => { a: T }`), where the
        // parser reads a following `/` as division but the tokenizer, scanning ahead, as a regular expression: such a
        // run is left undecided.
        let mut before_slash = false;
        // Whether an expression could start after the previous token, as the tokenizer tracks it.
        let mut after_expr_start = true;
        let mut first = true;
        loop {
            if !first && frames.is_empty() {
                return Ok(());
            }
            first = false;
            let ty = self.ty;
            if ty == TT::Eof || (ty == TT::Regexp && before_slash) {
                return Ok(());
            }
            before_slash = ty == TT::Void
                || ((ty == TT::Relational || ty == TT::BitShift)
                    && matches!(&self.value, TokVal::Op(o) if o.starts_with('>')))
                || (ty == TT::BraceR && self.expr_allowed);
            // A `!` right after an expression is a non-null assertion: `a! / 2` divides.
            if ty == TT::Prefix && self.op_is("!") && !after_expr_start && !self.ts_has_line_break_before() {
                self.expr_allowed = false;
            }
            after_expr_start = self.expr_allowed;
            let top = frames.len().checked_sub(1);
            if matches!(ty, TT::ParenL | TT::BraceL | TT::BracketL | TT::DollarBraceL) {
                frames.push((if ty == TT::ParenL { Some(self.start) } else { None }, false));
            } else if matches!(ty, TT::ParenR | TT::BraceR | TT::BracketR) {
                let popped = frames.pop();
                if let Some((Some(paren), marked)) = popped {
                    self.next(false)?;
                    let tail = self.ts_is_arrow_tail(marked)?;
                    self.ts.paren_arrow.insert(paren, tail);
                    continue;
                }
            } else if let Some(top) = top
                && frames[top].0.is_some()
                && !frames[top].1
            {
                if ty == TT::Colon {
                    frames[top].1 = true;
                } else if ty == TT::Question {
                    self.next(false)?;
                    if matches!(self.ty, TT::Colon | TT::Comma | TT::ParenR | TT::Eq) {
                        frames[top].1 = true;
                    }
                    continue;
                }
            }
            self.next(false)?;
        }
    }

    /// `tsIsArrowTail`, after a `)`: whether `=>` (for a marked list) or `: ReturnType =>` follows, with no line break
    /// before the `=>`.
    fn ts_is_arrow_tail(&mut self, marked: bool) -> R<bool> {
        if self.ty == TT::Arrow {
            return Ok(marked && !self.ts_has_line_break_before());
        }
        if self.ty != TT::Colon {
            return Ok(false);
        }
        self.ts_look_ahead(|p| {
            let tail = (|| -> R<bool> {
                p.next(false)?;
                p.ts_skip_type_or_predicate()?;
                Ok(p.ty == TT::Arrow && !p.ts_has_line_break_before())
            })();
            match tail {
                Err(e) if recoverable(&e) => Ok(false),
                other => other,
            }
        })
    }
}

/// Whether a statement is the placeholder of an erased declaration.
pub(super) fn is_erased(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::Unsupported { kind, .. } if *kind == ERASED)
}

/// Drops the placeholders of erased declarations from a statement list.
pub(super) fn drop_erased(list: &mut Vec<Stmt>) {
    list.retain(|s| !is_erased(s));
}
