//! Ordered, versionable prompts with explicit variables and inspectable sources.
use minijinja::machinery::ast;
use nofy_agent_runtime::{Error, Prompt, RunContext, registry::*};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptOrigin {
    pub kind: String,
    pub reference: String,
    pub version: String,
    #[serde(default)]
    pub location: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
pub enum FragmentContent {
    Literal(String),
    Template(String),
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptFragment {
    pub id: String,
    pub content: FragmentContent,
    pub source: PromptOrigin,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptDocument {
    pub fragments: Vec<PromptFragment>,
    pub variable_schema: Value,
    #[serde(default = "empty_object")]
    pub values: Value,
    #[serde(default = "separator")]
    pub separator: String,
}
fn empty_object() -> Value {
    json!({})
}
fn separator() -> String {
    "\n\n".into()
}

/// Explicit host-bound values. Templates have no filesystem, environment or
/// credential discovery. Reserved tool views are supplied by the runtime.
pub use nofy_agent_runtime::prompt::PromptVariables;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RenderedFragment {
    pub id: String,
    pub source: PromptOrigin,
    pub text: String,
    pub start_byte: usize,
    pub end_byte: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PromptPreview {
    pub text: String,
    pub fragments: Vec<RenderedFragment>,
    pub tools: Vec<String>,
}
pub struct DocumentPrompt {
    document: PromptDocument,
}

pub const MAX_PROMPT_BYTES: usize = 1024 * 1024;
pub const MAX_TEMPLATE_TOKENS: usize = 4096;
pub const MAX_AST_DEPTH: usize = 64;
pub const MAX_AST_NODES: usize = 4096;
pub const MAX_TEMPLATE_FUEL: u64 = 100_000;
const MAX_RANGE_ITEMS: usize = 4096;
const MAX_REPEAT_MULTIPLIER: i128 = 16;
const MAX_NON_NUMERIC_MULS: usize = 2;
const MAX_STATIC_BYTES: u64 = (2 * MAX_PROMPT_BYTES) as u64;
const UNKNOWN_VAR_BYTES: u64 = 65_536;
const MAX_INDENT_WIDTH: usize = 256;
const MAX_JOIN_ITEMS: usize = 4096;
const UNKNOWN_VAR_SEQ_WEIGHT: u64 = 64;

struct PromptOutput {
    bytes: Vec<u8>,
    limit: usize,
    cancel: Arc<AtomicBool>,
}
impl std::io::Write for PromptOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("prompt rendering cancelled"));
        }
        if self.bytes.len().saturating_add(bytes.len()) > self.limit {
            return Err(std::io::Error::other("rendered prompt exceeds 1 MiB"));
        }
        self.bytes
            .try_reserve(bytes.len())
            .map_err(std::io::Error::other)?;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Conservative static byte and sequence upper bound for an expression or bound variable.
/// `bytes` bounds materialized byte footprint (<= `MAX_STATIC_BYTES` = 2 MiB).
/// `seq` bounds iterable/sequence element count (<= `MAX_RANGE_ITEMS` = 4096).
#[derive(Clone, Copy, Debug)]
struct Weight {
    bytes: u64,
    seq: u64,
}

impl Weight {
    const SCALAR: Self = Self { bytes: 16, seq: 1 };
    const UNKNOWN_VAR: Self = Self {
        bytes: UNKNOWN_VAR_BYTES,
        seq: UNKNOWN_VAR_SEQ_WEIGHT,
    };

    fn check(self) -> Result<Self, Error> {
        if self.bytes > MAX_STATIC_BYTES {
            return Err(invalid(
                "prompt template exceeds static size amplification limit",
            ));
        }
        if self.seq > MAX_RANGE_ITEMS as u64 {
            return Err(invalid(
                "prompt template exceeds static sequence amplification limit",
            ));
        }
        Ok(self)
    }

    fn max_join(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.max(other.bytes),
            seq: self.seq.max(other.seq),
        }
    }
}

struct AstGuard {
    nodes: usize,
    non_numeric_muls: usize,
    in_loop: bool,
    in_capture: bool,
    in_mul: bool,
    var_weights: BTreeMap<String, Weight>,
}

impl AstGuard {
    fn new() -> Self {
        Self {
            nodes: 0,
            non_numeric_muls: 0,
            in_loop: false,
            in_capture: false,
            in_mul: false,
            var_weights: BTreeMap::new(),
        }
    }

    fn enter(&mut self, depth: usize) -> Result<(), Error> {
        if depth > MAX_AST_DEPTH {
            return Err(invalid("prompt template AST exceeds maximum nesting depth"));
        }
        self.nodes = self
            .nodes
            .checked_add(1)
            .filter(|n| *n <= MAX_AST_NODES)
            .ok_or_else(|| invalid("prompt template AST exceeds node limit"))?;
        Ok(())
    }

    fn bind_name(&mut self, name: &str, weight: Weight) {
        let merged = self
            .var_weights
            .get(name)
            .copied()
            .map_or(weight, |prev| prev.max_join(weight));
        self.var_weights.insert(name.to_owned(), merged);
    }

    fn bind_target(&mut self, target: &ast::Expr<'_>, weight: Weight) {
        match target {
            ast::Expr::Var(var) => {
                // Keep monotonic max weight per identifier so shadowing or branching
                // cannot reset an already-amplified variable's bound.
                self.bind_name(var.id, weight);
            }
            ast::Expr::List(list) => {
                for item in &list.items {
                    self.bind_target(item, weight);
                }
            }
            _ => {}
        }
    }

    /// Walks a statement and returns the conservative emitted byte bound contributed
    /// if the statement executes inside a capture block (`SetBlock` / `FilterBlock`).
    fn check_stmt(&mut self, stmt: &ast::Stmt<'_>, depth: usize) -> Result<u64, Error> {
        self.enter(depth)?;
        match stmt {
            ast::Stmt::Template(template) => {
                let mut emitted = 0u64;
                for child in &template.children {
                    emitted = emitted.saturating_add(self.check_stmt(child, depth + 1)?);
                }
                Ok(emitted)
            }
            ast::Stmt::EmitExpr(emit) => {
                let weight = self.check_expr(&emit.expr, depth + 1)?;
                Ok(weight.bytes)
            }
            ast::Stmt::EmitRaw(raw) => Ok(raw.raw.len() as u64),
            ast::Stmt::ForLoop(for_loop) => {
                if self.in_capture {
                    return Err(invalid(
                        "for loops are not permitted inside prompt capture blocks",
                    ));
                }
                let iter_weight = self.check_expr(&for_loop.iter, depth + 1)?;
                self.bind_target(&for_loop.target, iter_weight);
                // `adjacent_loop_items` exposes `loop.previtem` / `loop.nextitem`, which carry
                // elements of `iter`; bind implicit `loop` to `iter_weight` as well.
                self.bind_name("loop", iter_weight);
                self.check_expr(&for_loop.target, depth + 1)?;
                if let Some(filter) = &for_loop.filter_expr {
                    self.check_expr(filter, depth + 1)?;
                }
                let prev_loop = self.in_loop;
                self.in_loop = true;
                for child in &for_loop.body {
                    self.check_stmt(child, depth + 1)?;
                }
                self.in_loop = prev_loop;
                for child in &for_loop.else_body {
                    self.check_stmt(child, depth + 1)?;
                }
                Ok(0)
            }
            ast::Stmt::IfCond(cond) => {
                self.check_expr(&cond.expr, depth + 1)?;
                let saved = self.var_weights.clone();
                let mut true_emitted = 0u64;
                for child in &cond.true_body {
                    true_emitted = true_emitted.saturating_add(self.check_stmt(child, depth + 1)?);
                }
                let true_weights = std::mem::replace(&mut self.var_weights, saved);
                let mut false_emitted = 0u64;
                for child in &cond.false_body {
                    false_emitted =
                        false_emitted.saturating_add(self.check_stmt(child, depth + 1)?);
                }
                for (name, weight) in true_weights {
                    let merged = self
                        .var_weights
                        .get(&name)
                        .copied()
                        .map_or(weight, |other| other.max_join(weight));
                    self.var_weights.insert(name, merged);
                }
                Ok(true_emitted.max(false_emitted))
            }
            ast::Stmt::WithBlock(with_block) => {
                let mut bindings = Vec::with_capacity(with_block.assignments.len());
                for (target, expr) in &with_block.assignments {
                    self.check_expr(target, depth + 1)?;
                    let w = self.check_expr(expr, depth + 1)?;
                    bindings.push((target, w));
                }
                for (target, w) in bindings {
                    self.bind_target(target, w);
                }
                let mut emitted = 0u64;
                for child in &with_block.body {
                    emitted = emitted.saturating_add(self.check_stmt(child, depth + 1)?);
                }
                Ok(emitted)
            }
            ast::Stmt::Set(set) => {
                self.check_expr(&set.target, depth + 1)?;
                let weight = self.check_expr(&set.expr, depth + 1)?;
                self.bind_target(&set.target, weight);
                Ok(0)
            }
            ast::Stmt::SetBlock(block) => {
                self.check_expr(&block.target, depth + 1)?;
                let prev_capture = self.in_capture;
                self.in_capture = true;
                let mut emitted = 0u64;
                for child in &block.body {
                    emitted = emitted.saturating_add(self.check_stmt(child, depth + 1)?);
                    if emitted > MAX_STATIC_BYTES {
                        return Err(invalid(
                            "prompt capture block exceeds static size amplification limit",
                        ));
                    }
                }
                self.in_capture = prev_capture;
                let base = Weight {
                    bytes: emitted.max(1),
                    seq: 1,
                }
                .check()?;
                let captured = if let Some(filter) = &block.filter {
                    self.apply_block_filter(filter, base, depth + 1)?
                } else {
                    base
                };
                self.bind_target(&block.target, captured);
                Ok(0)
            }
            ast::Stmt::AutoEscape(auto) => {
                self.check_expr(&auto.enabled, depth + 1)?;
                let mut emitted = 0u64;
                for child in &auto.body {
                    emitted = emitted.saturating_add(self.check_stmt(child, depth + 1)?);
                }
                Ok(emitted)
            }
            ast::Stmt::FilterBlock(block) => {
                let prev_capture = self.in_capture;
                self.in_capture = true;
                let mut emitted = 0u64;
                for child in &block.body {
                    emitted = emitted.saturating_add(self.check_stmt(child, depth + 1)?);
                    if emitted > MAX_STATIC_BYTES {
                        return Err(invalid(
                            "prompt filter block exceeds static size amplification limit",
                        ));
                    }
                }
                self.in_capture = prev_capture;
                let base = Weight {
                    bytes: emitted.max(1),
                    seq: 1,
                }
                .check()?;
                let total = self.apply_block_filter(&block.filter, base, depth + 1)?;
                Ok(total.bytes)
            }
            ast::Stmt::Block(block) => {
                let mut emitted = 0u64;
                for child in &block.body {
                    emitted = emitted.saturating_add(self.check_stmt(child, depth + 1)?);
                }
                Ok(emitted)
            }
            ast::Stmt::Import(import) => {
                self.check_expr(&import.expr, depth + 1)?;
                self.check_expr(&import.name, depth + 1)?;
                Ok(0)
            }
            ast::Stmt::FromImport(import) => {
                self.check_expr(&import.expr, depth + 1)?;
                for (name, alias) in &import.names {
                    self.check_expr(name, depth + 1)?;
                    if let Some(alias) = alias {
                        self.check_expr(alias, depth + 1)?;
                    }
                }
                Ok(0)
            }
            ast::Stmt::Extends(ext) => {
                self.check_expr(&ext.name, depth + 1)?;
                Ok(0)
            }
            ast::Stmt::Include(inc) => {
                self.check_expr(&inc.name, depth + 1)?;
                Ok(0)
            }
            ast::Stmt::Macro(_) | ast::Stmt::CallBlock(_) => Err(invalid(
                "macros and call blocks are not permitted in prompt templates",
            )),
            ast::Stmt::Do(do_stmt) => {
                self.check_call(&do_stmt.call, depth + 1)?;
                Ok(0)
            }
        }
    }

    fn apply_block_filter(
        &mut self,
        filter_expr: &ast::Expr<'_>,
        captured: Weight,
        depth: usize,
    ) -> Result<Weight, Error> {
        if let ast::Expr::Filter(filter) = filter_expr {
            let mut input = captured;
            if let Some(inner) = &filter.expr {
                input = self.apply_block_filter(inner, input, depth + 1)?;
            }
            return self.eval_filter_weight(filter.name, input, &filter.args, depth + 1);
        }
        let w = self.check_expr(filter_expr, depth)?;
        Weight {
            bytes: captured.bytes.saturating_add(w.bytes),
            seq: 1,
        }
        .check()
    }

    fn eval_filter_weight(
        &mut self,
        name: &str,
        target: Weight,
        args: &[ast::CallArg<'_>],
        depth: usize,
    ) -> Result<Weight, Error> {
        let mut arg_weights = Vec::with_capacity(args.len());
        let mut arg_bytes = 0u64;
        let mut arg_seq = 0u64;
        for arg in args {
            let w = self.check_call_arg(arg, depth)?;
            arg_bytes = arg_bytes.saturating_add(w.bytes);
            arg_seq = arg_seq.saturating_add(w.seq);
            arg_weights.push(w);
        }
        let result = match name {
            "sum" | "length" | "count" | "int" | "float" | "abs" | "round" | "bool" => {
                Weight::SCALAR
            }
            "join" => {
                let sep_bytes = arg_weights.first().map_or(1, |w| w.bytes.max(1));
                Weight {
                    bytes: target
                        .bytes
                        .saturating_add(target.seq.saturating_mul(sep_bytes)),
                    seq: 1,
                }
            }
            "indent" => {
                let width = match args.first() {
                    Some(ast::CallArg::Pos(ast::Expr::Const(c))) => {
                        match i128::try_from(c.value.clone()) {
                            Ok(n) if (0..=MAX_INDENT_WIDTH as i128).contains(&n) => n as u64,
                            _ => {
                                return Err(invalid("indent width exceeds prompt limit"));
                            }
                        }
                    }
                    _ => MAX_INDENT_WIDTH as u64,
                };
                Weight {
                    bytes: target.bytes.saturating_mul(width.saturating_add(1)),
                    seq: 1,
                }
            }
            "escape" | "e" | "tojson" | "string" => Weight {
                bytes: target.bytes.saturating_mul(6),
                seq: 1,
            },
            "upper" | "lower" | "title" | "capitalize" => Weight {
                bytes: target.bytes.saturating_mul(3),
                seq: 1,
            },
            "replace" => {
                let to_bytes = arg_weights.get(1).map_or(1, |w| w.bytes.max(1));
                Weight {
                    bytes: target.bytes.saturating_mul(to_bytes),
                    seq: 1,
                }
            }
            "split" | "lines" => Weight {
                bytes: target.bytes.saturating_add(arg_bytes),
                seq: MAX_RANGE_ITEMS as u64,
            },
            _ => Weight {
                bytes: target.bytes.saturating_add(arg_bytes).max(1),
                seq: target.seq.max(arg_seq).max(1),
            },
        };
        result.check()
    }

    fn check_call(&mut self, call: &ast::Call<'_>, depth: usize) -> Result<Weight, Error> {
        let callee_weight = self.check_expr(&call.expr, depth + 1)?;
        let mut arg_bytes = 0u64;
        let mut arg_seq = 0u64;
        for arg in &call.args {
            let w = self.check_call_arg(arg, depth + 1)?;
            arg_bytes = arg_bytes.saturating_add(w.bytes);
            arg_seq = arg_seq.saturating_add(w.seq);
        }
        if matches!(call.identify_call(), ast::CallType::Function("range")) {
            let range_seq = match call.args.as_slice() {
                [ast::CallArg::Pos(ast::Expr::Const(c))] => i128::try_from(c.value.clone())
                    .ok()
                    .filter(|n| (0..=MAX_RANGE_ITEMS as i128).contains(n))
                    .map_or(MAX_RANGE_ITEMS as u64, |n| n as u64),
                _ => MAX_RANGE_ITEMS as u64,
            };
            return Weight {
                bytes: range_seq.max(1).saturating_mul(8),
                seq: range_seq.max(1),
            }
            .check();
        }
        Weight {
            bytes: callee_weight.bytes.max(1).saturating_add(arg_bytes),
            seq: arg_seq.max(1),
        }
        .check()
    }

    fn check_call_arg(&mut self, arg: &ast::CallArg<'_>, depth: usize) -> Result<Weight, Error> {
        match arg {
            ast::CallArg::Pos(e)
            | ast::CallArg::Kwarg(_, e)
            | ast::CallArg::PosSplat(e)
            | ast::CallArg::KwargSplat(e) => self.check_expr(e, depth + 1),
        }
    }

    fn check_expr(&mut self, expr: &ast::Expr<'_>, depth: usize) -> Result<Weight, Error> {
        self.enter(depth)?;
        match expr {
            ast::Expr::Var(var) => Ok(self
                .var_weights
                .get(var.id)
                .copied()
                .unwrap_or(Weight::UNKNOWN_VAR)),
            ast::Expr::Const(c) => {
                let bytes = c
                    .value
                    .as_str()
                    .map_or(Weight::SCALAR.bytes, |s| (s.len() as u64).max(1));
                Weight { bytes, seq: 1 }.check()
            }
            ast::Expr::Slice(slice) => {
                let target = self.check_expr(&slice.expr, depth + 1)?;
                if let Some(start) = &slice.start {
                    self.check_expr(start, depth + 1)?;
                }
                if let Some(stop) = &slice.stop {
                    self.check_expr(stop, depth + 1)?;
                }
                if let Some(step) = &slice.step {
                    self.check_expr(step, depth + 1)?;
                }
                Ok(target)
            }
            ast::Expr::UnaryOp(unary) => self.check_expr(&unary.expr, depth + 1),
            ast::Expr::BinOp(binop) => match binop.op {
                ast::BinOpKind::Mul => {
                    let prev_mul = self.in_mul;
                    self.in_mul = true;
                    let lw = self.check_expr(&binop.left, depth + 1)?;
                    let rw = self.check_expr(&binop.right, depth + 1)?;
                    self.in_mul = prev_mul;
                    self.validate_mul(&binop.left, &binop.right, lw, rw)
                }
                ast::BinOpKind::Concat => {
                    let lw = self.check_expr(&binop.left, depth + 1)?;
                    let rw = self.check_expr(&binop.right, depth + 1)?;
                    Weight {
                        bytes: lw.bytes.saturating_add(rw.bytes),
                        seq: 1,
                    }
                    .check()
                }
                ast::BinOpKind::Add => {
                    let lw = self.check_expr(&binop.left, depth + 1)?;
                    let rw = self.check_expr(&binop.right, depth + 1)?;
                    if is_numeric_const(&binop.left) && is_numeric_const(&binop.right) {
                        Ok(Weight::SCALAR)
                    } else {
                        Weight {
                            bytes: lw.bytes.saturating_add(rw.bytes),
                            seq: lw.seq.saturating_add(rw.seq),
                        }
                        .check()
                    }
                }
                _ => {
                    self.check_expr(&binop.left, depth + 1)?;
                    self.check_expr(&binop.right, depth + 1)?;
                    Ok(Weight::SCALAR)
                }
            },
            ast::Expr::IfExpr(if_expr) => {
                self.check_expr(&if_expr.test_expr, depth + 1)?;
                let tw = self.check_expr(&if_expr.true_expr, depth + 1)?;
                let fw = if let Some(false_expr) = &if_expr.false_expr {
                    self.check_expr(false_expr, depth + 1)?
                } else {
                    Weight::SCALAR
                };
                Ok(tw.max_join(fw))
            }
            ast::Expr::Filter(filter) => {
                let target = if let Some(target) = &filter.expr {
                    self.check_expr(target, depth + 1)?
                } else {
                    Weight::SCALAR
                };
                self.eval_filter_weight(filter.name, target, &filter.args, depth + 1)
            }
            ast::Expr::Test(test) => {
                self.check_expr(&test.expr, depth + 1)?;
                for arg in &test.args {
                    self.check_call_arg(arg, depth + 1)?;
                }
                Ok(Weight::SCALAR)
            }
            ast::Expr::GetAttr(attr) => {
                let target = self.check_expr(&attr.expr, depth + 1)?;
                Ok(target)
            }
            ast::Expr::GetItem(item) => {
                let target = self.check_expr(&item.expr, depth + 1)?;
                self.check_expr(&item.subscript_expr, depth + 1)?;
                Ok(target)
            }
            ast::Expr::Call(call) => self.check_call(call, depth + 1),
            ast::Expr::List(list) => {
                let mut bytes = 0u64;
                for item in &list.items {
                    let w = self.check_expr(item, depth + 1)?;
                    bytes = bytes.saturating_add(w.bytes);
                }
                Weight {
                    bytes: bytes.max(1),
                    seq: (list.items.len() as u64).max(1),
                }
                .check()
            }
            ast::Expr::Map(map) => {
                let mut bytes = 0u64;
                for key in &map.keys {
                    let w = self.check_expr(key, depth + 1)?;
                    bytes = bytes.saturating_add(w.bytes);
                }
                for val in &map.values {
                    let w = self.check_expr(val, depth + 1)?;
                    bytes = bytes.saturating_add(w.bytes);
                }
                Weight {
                    bytes: bytes.max(1),
                    seq: (map.keys.len() as u64).max(1),
                }
                .check()
            }
        }
    }

    /// Prevent compile-time constant folding (`'x' * 1099511627776`) and runtime
    /// string/iterable repeat amplification (`team * n`, `r * 16`, `range(...) * ...`)
    /// from causing unbounded allocations, zero-fuel filter hangs, or aborts in-process.
    fn validate_mul(
        &mut self,
        left: &ast::Expr<'_>,
        right: &ast::Expr<'_>,
        left_weight: Weight,
        right_weight: Weight,
    ) -> Result<Weight, Error> {
        if is_numeric_const(left) && is_numeric_const(right) {
            return Ok(Weight::SCALAR);
        }
        if self.in_loop || self.in_mul {
            return Err(invalid(
                "unbounded or chained multiplication is not permitted in prompt templates",
            ));
        }
        if expr_is_iterable_producer(left) || expr_is_iterable_producer(right) {
            return Err(invalid(
                "repeating sequences or ranges with `*` is not permitted in prompt templates",
            ));
        }
        let (factor, base) = if let Some(n) = const_small_repeat_int(left) {
            (n as u64, right_weight)
        } else if let Some(n) = const_small_repeat_int(right) {
            (n as u64, left_weight)
        } else {
            return Err(invalid(
                "prompt template multiplication requires numeric constants or a small integer bound (<= 16)",
            ));
        };
        if base.seq > UNKNOWN_VAR_SEQ_WEIGHT {
            return Err(invalid(
                "repeating sequences or ranges with `*` is not permitted in prompt templates",
            ));
        }
        self.non_numeric_muls += 1;
        if self.non_numeric_muls > MAX_NON_NUMERIC_MULS {
            return Err(invalid(
                "prompt template exceeds bounded multiplication limit",
            ));
        }
        let mult = factor.max(1);
        Weight {
            bytes: base.bytes.saturating_mul(mult),
            seq: base.seq.saturating_mul(mult),
        }
        .check()
    }
}

fn is_numeric_const(expr: &ast::Expr<'_>) -> bool {
    matches!(
        expr,
        ast::Expr::Const(c) if c.value.is_number()
    )
}

fn const_small_repeat_int(expr: &ast::Expr<'_>) -> Option<i128> {
    let ast::Expr::Const(c) = expr else {
        return None;
    };
    let n = i128::try_from(c.value.clone()).ok()?;
    (0..=MAX_REPEAT_MULTIPLIER).contains(&n).then_some(n)
}

fn expr_is_iterable_producer(expr: &ast::Expr<'_>) -> bool {
    match expr {
        ast::Expr::List(_) => true,
        ast::Expr::Call(call) => matches!(call.identify_call(), ast::CallType::Function("range")),
        _ => false,
    }
}

/// Pure lexer + AST pre-validation for a single template fragment.
/// Does not compile bytecode or constant-fold expressions.
pub fn validate_template_syntax(source: &str) -> Result<usize, Error> {
    let mut tokens = 0usize;
    for token in
        minijinja::machinery::tokenize(source, false, Default::default(), Default::default())
    {
        token.map_err(|e| invalid(e.to_string()))?;
        tokens += 1;
        if tokens > MAX_TEMPLATE_TOKENS {
            return Err(invalid("prompt templates exceed 4096 tokens"));
        }
    }
    let parsed =
        minijinja::machinery::parse(source, "<prompt>", Default::default(), Default::default())
            .map_err(|e| invalid(e.to_string()))?;
    let mut guard = AstGuard::new();
    guard.check_stmt(&parsed, 0)?;
    Ok(tokens)
}

/// Pure structure, token-budget, and AST safety validation for a `PromptDocument`.
pub fn validate_syntax(document: &PromptDocument) -> Result<(), Error> {
    DocumentPrompt::validate_structure(document)?;
    let mut total_tokens = 0usize;
    for fragment in &document.fragments {
        let FragmentContent::Template(source) = &fragment.content else {
            continue;
        };
        let count = validate_template_syntax(source)?;
        total_tokens = total_tokens.saturating_add(count);
        if total_tokens > MAX_TEMPLATE_TOKENS {
            return Err(invalid("prompt templates exceed 4096 tokens"));
        }
    }
    Ok(())
}

/// Pure in-process bounded rendering helper for `PromptDocument`.
pub fn render_document(
    document: &PromptDocument,
    variables: &PromptVariables,
    tools: &[String],
) -> Result<PromptPreview, Error> {
    render_document_cancellable(document, variables, tools, Arc::new(AtomicBool::new(false)))
}

/// Cancellation-aware bounded rendering helper for `PromptDocument`.
pub fn render_document_cancellable(
    document: &PromptDocument,
    variables: &PromptVariables,
    tools: &[String],
    cancel: Arc<AtomicBool>,
) -> Result<PromptPreview, Error> {
    DocumentPrompt::new(document.clone())?.preview_with_cancel(variables, tools, cancel)
}

impl DocumentPrompt {
    pub fn new(document: PromptDocument) -> Result<Self, Error> {
        Self::validate_syntax(&document)?;
        let env = environment(Arc::new(AtomicBool::new(false)));
        for fragment in &document.fragments {
            if let FragmentContent::Template(text) = &fragment.content {
                env.template_from_str(text)
                    .map_err(|e| invalid(e.to_string()))?;
            }
        }
        Ok(Self { document })
    }
    /// Pure syntax, token-budget, and AST pre-validation without constant-folding.
    pub fn validate_syntax(document: &PromptDocument) -> Result<(), Error> {
        validate_syntax(document)
    }
    /// Validate data/schema only without invoking the template lexer or parser.
    pub fn validate_structure(document: &PromptDocument) -> Result<(), Error> {
        nofy_agent_runtime::settings::validate_json_schema(&document.variable_schema)?;
        if !document.values.is_object()
            || document.fragments.is_empty()
            || document.fragments.len() > 128
            || document.separator.len() > 1024
            || document.variable_schema.get("type").and_then(Value::as_str) != Some("object")
        {
            return Err(invalid(
                "prompt requires fragments, object variables and bounded separator",
            ));
        }
        if document
            .values
            .as_object()
            .is_some_and(|map| map.keys().any(|key| reserved(key)))
        {
            return Err(invalid("tools and tool_names are reserved prompt values"));
        }
        let mut ids = BTreeSet::new();
        let mut total = 0usize;
        for fragment in &document.fragments {
            if fragment.id.trim().is_empty()
                || !ids.insert(&fragment.id)
                || fragment.source.kind.trim().is_empty()
                || fragment.source.reference.trim().is_empty()
                || fragment.source.version.trim().is_empty()
            {
                return Err(invalid(
                    "prompt fragments need unique IDs and versioned sources",
                ));
            }
            let text = match &fragment.content {
                FragmentContent::Literal(text) => text,
                FragmentContent::Template(text) => text,
            };
            total = total.saturating_add(text.len());
            if total > MAX_PROMPT_BYTES {
                return Err(invalid("prompt source exceeds 1 MiB"));
            }
        }
        Ok(())
    }
    pub fn preview(
        &self,
        variables: &PromptVariables,
        tools: &[String],
    ) -> Result<PromptPreview, Error> {
        self.preview_with_cancel(variables, tools, Arc::new(AtomicBool::new(false)))
    }
    pub fn preview_with_cancel(
        &self,
        variables: &PromptVariables,
        tools: &[String],
        cancel: Arc<AtomicBool>,
    ) -> Result<PromptPreview, Error> {
        if cancel.load(Ordering::Relaxed) {
            return Err(Error::Cancelled);
        }
        if variables.0.keys().any(|key| reserved(key)) {
            return Err(invalid("runtime cannot override the tool view"));
        }
        let mut values = self
            .document
            .values
            .as_object()
            .ok_or_else(|| invalid("prompt values must be an object"))?
            .clone();
        values.extend(variables.0.clone());
        let values = Value::Object(values);
        if serde_json::to_vec(&values)
            .map_err(|e| invalid(e.to_string()))?
            .len()
            > 65536
        {
            return Err(invalid("prompt variable values exceed 64 KiB"));
        }
        nofy_agent_runtime::settings::validate_json_value(&self.document.variable_schema, &values)?;
        let mut values = values
            .as_object()
            .ok_or_else(|| invalid("prompt values must be an object"))?
            .clone();
        values.insert("tools".into(), json!(tools));
        values.insert("tool_names".into(), json!(tools.join(", ")));
        let env = environment(cancel.clone());
        let mut text = String::new();
        let mut fragments = Vec::new();
        for fragment in &self.document.fragments {
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let separator = if fragments.is_empty() {
                ""
            } else {
                &self.document.separator
            };
            let remaining = MAX_PROMPT_BYTES
                .checked_sub(text.len().saturating_add(separator.len()))
                .ok_or_else(|| invalid("rendered prompt exceeds 1 MiB"))?;
            let rendered = match &fragment.content {
                FragmentContent::Literal(text) => text.clone(),
                FragmentContent::Template(template) => {
                    let mut output = PromptOutput {
                        bytes: Vec::new(),
                        limit: remaining,
                        cancel: cancel.clone(),
                    };
                    env.template_from_str(template)
                        .map_err(|e| invalid(e.to_string()))?
                        .render_captured_to(&values, &mut output)
                        .map_err(|e| {
                            if cancel.load(Ordering::Relaxed) {
                                Error::Cancelled
                            } else {
                                invalid(e.to_string())
                            }
                        })?;
                    String::from_utf8(output.bytes)
                        .map_err(|_| invalid("invalid rendered prompt UTF-8"))?
                }
            };
            if rendered.len() > remaining {
                return Err(invalid("rendered prompt exceeds 1 MiB"));
            }
            text.push_str(separator);
            let start_byte = text.len();
            text.push_str(&rendered);
            fragments.push(RenderedFragment {
                id: fragment.id.clone(),
                source: fragment.source.clone(),
                text: rendered,
                start_byte,
                end_byte: text.len(),
            });
        }
        Ok(PromptPreview {
            text,
            fragments,
            tools: tools.to_vec(),
        })
    }
}
fn reserved(key: &str) -> bool {
    matches!(key, "tools" | "tool_names")
}

fn mj_err(msg: &'static str) -> minijinja::Error {
    minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, msg)
}

fn bounded_range(
    lower: isize,
    upper: Option<isize>,
    step: Option<isize>,
) -> Result<minijinja::Value, minijinja::Error> {
    let step = step.unwrap_or(1);
    if step == 0 {
        return Err(mj_err("cannot create range with step of 0"));
    }
    let (start, end) = match upper {
        Some(upper) => (lower, upper),
        None => (0, lower),
    };
    let start_i = start as i128;
    let end_i = end as i128;
    let step_i = step as i128;
    let len = if step_i > 0 {
        if start_i >= end_i {
            0usize
        } else {
            let span = end_i - start_i;
            usize::try_from((span + step_i - 1) / step_i).unwrap_or(usize::MAX)
        }
    } else if start_i <= end_i {
        0usize
    } else {
        let span = start_i - end_i;
        let abs_step = -step_i;
        usize::try_from((span + abs_step - 1) / abs_step).unwrap_or(usize::MAX)
    };
    if len > MAX_RANGE_ITEMS {
        return Err(mj_err("range exceeds prompt iteration limit"));
    }
    let mut items = Vec::with_capacity(len);
    for i in 0..len {
        let next_i = start_i
            .checked_add((i as i128).saturating_mul(step_i))
            .ok_or_else(|| mj_err("range element overflow"))?;
        let next = isize::try_from(next_i).map_err(|_| mj_err("range element overflow"))?;
        items.push(next);
    }
    Ok(minijinja::Value::from(items))
}

fn collect_bounded_iter(
    value: &minijinja::Value,
    cancel: &AtomicBool,
) -> Result<Vec<minijinja::Value>, minijinja::Error> {
    let iter = value.try_iter()?;
    let mut items = Vec::new();
    let mut approx_bytes = 0usize;
    for item in iter {
        if cancel.load(Ordering::Relaxed) {
            return Err(mj_err("prompt rendering cancelled"));
        }
        if items.len() >= MAX_RANGE_ITEMS {
            return Err(mj_err("iterable exceeds prompt item limit"));
        }
        let item_bytes = item.as_str().map_or(16, |s| s.len().saturating_add(16));
        approx_bytes = approx_bytes.saturating_add(item_bytes);
        if approx_bytes > MAX_PROMPT_BYTES {
            return Err(mj_err("iterable exceeds 1 MiB prompt limit"));
        }
        items.push(item);
    }
    Ok(items)
}

fn bounded_indent(
    value: String,
    width: usize,
    indent_first_line: Option<bool>,
    indent_blank_lines: Option<bool>,
) -> Result<String, minijinja::Error> {
    if width > MAX_INDENT_WIDTH {
        return Err(mj_err("indent width exceeds prompt limit"));
    }
    let indent_first = indent_first_line.unwrap_or(false);
    let indent_blank = indent_blank_lines.unwrap_or(false);
    let prefix = " ".repeat(width);
    let mut out = String::new();
    let mut first = true;
    for chunk in value.split_inclusive('\n') {
        let blank = chunk.trim_matches(['\r', '\n']).is_empty();
        let should_indent = (!first || indent_first) && (!blank || indent_blank);
        let add = chunk.len() + if should_indent { prefix.len() } else { 0 };
        if out.len().saturating_add(add) > MAX_PROMPT_BYTES {
            return Err(mj_err("indented text exceeds 1 MiB prompt limit"));
        }
        if should_indent {
            out.push_str(&prefix);
        }
        out.push_str(chunk);
        first = false;
    }
    Ok(out)
}

fn bounded_replace_filter(
    value: String,
    from: String,
    to: String,
) -> Result<String, minijinja::Error> {
    if value.is_empty() {
        return Ok(value);
    }
    let mut out = String::new();
    let push_checked = |out: &mut String, piece: &str| -> Result<(), minijinja::Error> {
        if out.len().saturating_add(piece.len()) > MAX_PROMPT_BYTES {
            return Err(mj_err("replaced text exceeds 1 MiB prompt limit"));
        }
        out.push_str(piece);
        Ok(())
    };
    if from.is_empty() {
        push_checked(&mut out, &to)?;
        for ch in value.chars() {
            let mut buf = [0u8; 4];
            push_checked(&mut out, ch.encode_utf8(&mut buf))?;
            push_checked(&mut out, &to)?;
        }
    } else {
        let mut last = 0usize;
        for (start, matched) in value.match_indices(&from) {
            push_checked(&mut out, &value[last..start])?;
            push_checked(&mut out, &to)?;
            last = start + matched.len();
        }
        push_checked(&mut out, &value[last..])?;
    }
    Ok(out)
}

fn bounded_join_filter(
    value: &minijinja::Value,
    sep: Option<String>,
    cancel: &AtomicBool,
) -> Result<String, minijinja::Error> {
    let sep = sep.unwrap_or_default();
    let iter = value.try_iter()?;
    let mut out = String::new();
    for (idx, item) in iter.enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(mj_err("prompt rendering cancelled"));
        }
        if idx >= MAX_JOIN_ITEMS {
            return Err(mj_err("join exceeds prompt item limit"));
        }
        if idx > 0 {
            if out.len().saturating_add(sep.len()) > MAX_PROMPT_BYTES {
                return Err(mj_err("joined text exceeds 1 MiB prompt limit"));
            }
            out.push_str(&sep);
        }
        let text = item.to_string();
        if out.len().saturating_add(text.len()) > MAX_PROMPT_BYTES {
            return Err(mj_err("joined text exceeds 1 MiB prompt limit"));
        }
        out.push_str(&text);
    }
    Ok(out)
}

fn bounded_case_filter(value: String, upper: bool) -> Result<String, minijinja::Error> {
    let mut out = String::new();
    for ch in value.chars() {
        let mut push_ch = |c: char| -> Result<(), minijinja::Error> {
            if out.len().saturating_add(c.len_utf8()) > MAX_PROMPT_BYTES {
                return Err(mj_err("transformed text exceeds 1 MiB prompt limit"));
            }
            out.push(c);
            Ok(())
        };
        if upper {
            for mapped in ch.to_uppercase() {
                push_ch(mapped)?;
            }
        } else {
            for mapped in ch.to_lowercase() {
                push_ch(mapped)?;
            }
        }
    }
    Ok(out)
}

fn bounded_split_filter(
    value: String,
    sep: Option<String>,
    maxsplits: Option<i64>,
) -> Result<Vec<String>, minijinja::Error> {
    let mut parts = Vec::new();
    let mut total = 0usize;
    let limit = maxsplits
        .filter(|m| *m >= 0)
        .and_then(|m| usize::try_from(m).ok())
        .map(|m| m.saturating_add(1));
    let mut push_part = |part: &str| -> Result<(), minijinja::Error> {
        if parts.len() >= MAX_RANGE_ITEMS {
            return Err(mj_err("split exceeds prompt item limit"));
        }
        total = total.saturating_add(part.len());
        if total > MAX_PROMPT_BYTES {
            return Err(mj_err("split exceeds 1 MiB prompt limit"));
        }
        parts.push(part.to_owned());
        Ok(())
    };
    match (sep.as_deref(), limit) {
        (None, None) => {
            for part in value.split_whitespace() {
                push_part(part)?;
            }
        }
        (None, Some(n)) => {
            for part in value.split_whitespace().take(n) {
                push_part(part)?;
            }
        }
        (Some(delim), None) => {
            for part in value.split(delim) {
                push_part(part)?;
            }
        }
        (Some(delim), Some(n)) => {
            for part in value.splitn(n, delim) {
                push_part(part)?;
            }
        }
    }
    Ok(parts)
}

fn bounded_lines_filter(value: String) -> Result<Vec<String>, minijinja::Error> {
    let mut out = Vec::new();
    for line in value.lines() {
        if out.len() >= MAX_RANGE_ITEMS {
            return Err(mj_err("lines exceeds prompt item limit"));
        }
        out.push(line.to_owned());
    }
    Ok(out)
}

fn bounded_sum_filter(
    value: &minijinja::Value,
    cancel: &AtomicBool,
) -> Result<minijinja::Value, minijinja::Error> {
    let items = collect_bounded_iter(value, cancel)?;
    let mut int_sum = 0i128;
    let mut float_sum = 0.0f64;
    let mut is_float = false;
    for item in items {
        if !is_float && let Ok(i) = i128::try_from(item.clone()) {
            int_sum = int_sum
                .checked_add(i)
                .ok_or_else(|| mj_err("sum overflow"))?;
            continue;
        }
        if let Ok(f) = f64::try_from(item) {
            if !is_float {
                float_sum = int_sum as f64;
                is_float = true;
            }
            float_sum += f;
        } else {
            return Err(mj_err("sum requires numeric items"));
        }
    }
    if is_float {
        Ok(minijinja::Value::from(float_sum))
    } else {
        Ok(minijinja::Value::from(int_sum))
    }
}

fn bounded_tojson_filter(value: &minijinja::Value) -> Result<String, minijinja::Error> {
    struct BoundedVec {
        bytes: Vec<u8>,
    }
    impl std::io::Write for BoundedVec {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.bytes.len().saturating_add(buf.len()) > MAX_PROMPT_BYTES {
                return Err(std::io::Error::other("tojson exceeds 1 MiB prompt limit"));
            }
            self.bytes
                .try_reserve(buf.len())
                .map_err(std::io::Error::other)?;
            self.bytes.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut writer = BoundedVec { bytes: Vec::new() };
    serde_json::to_writer(&mut writer, value)
        .map_err(|_| mj_err("tojson failed or exceeded 1 MiB prompt limit"))?;
    String::from_utf8(writer.bytes).map_err(|_| mj_err("invalid UTF-8 from tojson"))
}

/// Default-deny MiniJinja environment: built from `Environment::empty()` with ONLY
/// explicitly vetted O(1) tests/scalar filters and strictly bounded collection/string filters.
fn environment(cancel: Arc<AtomicBool>) -> minijinja::Environment<'static> {
    use minijinja::{filters, functions, tests};
    let mut env = minijinja::Environment::empty();
    env.set_undefined_behavior(minijinja::UndefinedBehavior::Strict);
    env.set_fuel(Some(MAX_TEMPLATE_FUEL));
    env.set_recursion_limit(MAX_AST_DEPTH);

    // Globals (explicit whitelist: no `namespace`, no `debug`).
    env.add_function("range", bounded_range);
    env.add_function("dict", functions::dict);

    // Pure O(1) tests.
    env.add_test("defined", tests::is_defined);
    env.add_test("undefined", tests::is_undefined);
    env.add_test("none", tests::is_none);
    env.add_test("boolean", tests::is_boolean);
    env.add_test("number", tests::is_number);
    env.add_test("integer", tests::is_integer);
    env.add_test("float", tests::is_float);
    env.add_test("string", tests::is_string);
    env.add_test("sequence", tests::is_sequence);
    env.add_test("mapping", tests::is_mapping);
    env.add_test("iterable", tests::is_iterable);
    env.add_test("odd", tests::is_odd);
    env.add_test("even", tests::is_even);
    env.add_test("divisibleby", tests::is_divisibleby);
    env.add_test("startingwith", tests::is_startingwith);
    env.add_test("endingwith", tests::is_endingwith);
    env.add_test("lower", tests::is_lower);
    env.add_test("upper", tests::is_upper);
    env.add_test("eq", tests::is_eq);
    env.add_test("equalto", tests::is_eq);
    env.add_test("==", tests::is_eq);
    env.add_test("ne", tests::is_ne);
    env.add_test("!=", tests::is_ne);
    env.add_test("lt", tests::is_lt);
    env.add_test("lessthan", tests::is_lt);
    env.add_test("<", tests::is_lt);
    env.add_test("le", tests::is_le);
    env.add_test("<=", tests::is_le);
    env.add_test("gt", tests::is_gt);
    env.add_test("greaterthan", tests::is_gt);
    env.add_test(">", tests::is_gt);
    env.add_test("ge", tests::is_ge);
    env.add_test(">=", tests::is_ge);
    env.add_test("in", tests::is_in);
    env.add_test("true", tests::is_true);
    env.add_test("false", tests::is_false);

    // Safe scalar & O(1) filters (excludes `batch`, `slice`, `format`, `pprint`, `chain`, `zip`,
    // `groupby`, `select*`, `reject*`, `map`, `dictsort`, `urlencode`).
    env.add_filter("safe", filters::safe);
    env.add_filter("escape", filters::escape);
    env.add_filter("e", filters::escape);
    env.add_filter("length", filters::length);
    env.add_filter("count", filters::length);
    env.add_filter("default", filters::default);
    env.add_filter("d", filters::default);
    env.add_filter("abs", filters::abs);
    env.add_filter("int", filters::int);
    env.add_filter("float", filters::float);
    env.add_filter("round", filters::round);
    env.add_filter("bool", filters::bool);
    env.add_filter("attr", filters::attr);
    env.add_filter("trim", filters::trim);
    env.add_filter("first", filters::first);
    env.add_filter("last", filters::last);

    // Bounded string filters.
    env.add_filter("upper", |v: String| bounded_case_filter(v, true));
    env.add_filter("lower", |v: String| bounded_case_filter(v, false));
    env.add_filter("title", |v: String| -> Result<String, minijinja::Error> {
        if v.len() > MAX_PROMPT_BYTES {
            return Err(mj_err("text exceeds 1 MiB prompt limit"));
        }
        let out = filters::title(v.into());
        if out.len() > MAX_PROMPT_BYTES {
            return Err(mj_err("text exceeds 1 MiB prompt limit"));
        }
        Ok(out)
    });
    env.add_filter(
        "capitalize",
        |v: String| -> Result<String, minijinja::Error> {
            if v.len() > MAX_PROMPT_BYTES {
                return Err(mj_err("text exceeds 1 MiB prompt limit"));
            }
            let out = filters::capitalize(v.into());
            if out.len() > MAX_PROMPT_BYTES {
                return Err(mj_err("text exceeds 1 MiB prompt limit"));
            }
            Ok(out)
        },
    );
    env.add_filter(
        "string",
        |v: &minijinja::Value| -> Result<String, minijinja::Error> {
            let s = v.to_string();
            if s.len() > MAX_PROMPT_BYTES {
                return Err(mj_err("string exceeds 1 MiB prompt limit"));
            }
            Ok(s)
        },
    );
    env.add_filter("indent", bounded_indent);
    env.add_filter("replace", bounded_replace_filter);
    env.add_filter("split", bounded_split_filter);
    env.add_filter("lines", bounded_lines_filter);
    env.add_filter("tojson", bounded_tojson_filter);

    // Bounded collection/aggregate filters (strict item + byte + cancellation caps).
    let c = cancel.clone();
    env.add_filter("join", move |v: &minijinja::Value, sep: Option<String>| {
        bounded_join_filter(v, sep, &c)
    });
    let c = cancel.clone();
    env.add_filter(
        "list",
        move |v: &minijinja::Value| -> Result<minijinja::Value, minijinja::Error> {
            Ok(minijinja::Value::from(collect_bounded_iter(v, &c)?))
        },
    );
    let c = cancel.clone();
    env.add_filter("sum", move |v: &minijinja::Value| bounded_sum_filter(v, &c));
    let c = cancel.clone();
    env.add_filter(
        "reverse",
        move |v: &minijinja::Value| -> Result<minijinja::Value, minijinja::Error> {
            if let Some(s) = v.as_str() {
                if s.len() > MAX_PROMPT_BYTES {
                    return Err(mj_err("text exceeds 1 MiB prompt limit"));
                }
                return Ok(minijinja::Value::from(s.chars().rev().collect::<String>()));
            }
            let mut items = collect_bounded_iter(v, &c)?;
            items.reverse();
            Ok(minijinja::Value::from(items))
        },
    );
    let c = cancel.clone();
    env.add_filter(
        "sort",
        move |v: &minijinja::Value| -> Result<minijinja::Value, minijinja::Error> {
            let mut items = collect_bounded_iter(v, &c)?;
            items.sort();
            Ok(minijinja::Value::from(items))
        },
    );
    let c = cancel.clone();
    env.add_filter(
        "unique",
        move |v: &minijinja::Value| -> Result<minijinja::Value, minijinja::Error> {
            let items = collect_bounded_iter(v, &c)?;
            let mut seen = Vec::new();
            for item in items {
                if !seen.contains(&item) {
                    seen.push(item);
                }
            }
            Ok(minijinja::Value::from(seen))
        },
    );
    let c = cancel.clone();
    env.add_filter(
        "min",
        move |v: &minijinja::Value| -> Result<minijinja::Value, minijinja::Error> {
            let items = collect_bounded_iter(v, &c)?;
            Ok(items
                .into_iter()
                .min()
                .unwrap_or(minijinja::Value::UNDEFINED))
        },
    );
    let c = cancel.clone();
    env.add_filter(
        "max",
        move |v: &minijinja::Value| -> Result<minijinja::Value, minijinja::Error> {
            let items = collect_bounded_iter(v, &c)?;
            Ok(items
                .into_iter()
                .max()
                .unwrap_or(minijinja::Value::UNDEFINED))
        },
    );
    let c = cancel;
    env.add_filter(
        "items",
        move |v: &minijinja::Value| -> Result<minijinja::Value, minijinja::Error> {
            let keys = collect_bounded_iter(v, &c)?;
            let mut pairs = Vec::with_capacity(keys.len());
            for key in keys {
                let val = v.get_item(&key)?;
                pairs.push(minijinja::Value::from(vec![key, val]));
            }
            Ok(minijinja::Value::from(pairs))
        },
    );

    env
}
fn invalid(message: impl Into<String>) -> Error {
    Error::Composition(message.into())
}
#[async_trait::async_trait]
impl Prompt for DocumentPrompt {
    async fn render(&self, context: &RunContext, tools: &[String]) -> Result<String, Error> {
        let variables = context
            .capabilities
            .get::<PromptVariables>()
            .as_deref()
            .cloned()
            .unwrap_or_default();
        Ok(self.preview(&variables, tools)?.text)
    }
}
pub struct DocumentPromptFactory;
impl ModuleFactory for DocumentPromptFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "prompt.document".into(),
            revision: "1".into(),
            kind: ModuleKind::Prompt,
            config_schema: json!({"type":"object","additionalProperties":false,"required":["fragments","variable_schema"],"properties":{
                "fragments":{"type":"array","minItems":1,"maxItems":128,"items":{"type":"object","additionalProperties":false,"required":["id","content","source"],"properties":{
                    "id":{"type":"string","minLength":1},"content":{"type":"object","additionalProperties":false,"required":["kind","text"],"properties":{"kind":{"enum":["literal","template"]},"text":{"type":"string","maxLength":1048576}}},
                    "source":{"type":"object","additionalProperties":false,"required":["kind","reference","version"],"properties":{"kind":{"type":"string"},"reference":{"type":"string"},"version":{"type":"string"},"location":{"type":["string","null"]}}}
                }}},"variable_schema":{"type":"object"},"values":{"type":"object"},"separator":{"type":"string","maxLength":1024}
            }}),
            input_schema: None,
            output_schema: None,
            dependencies: BTreeMap::new(),
            required_capabilities: Default::default(),
        }
    }
    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        let document: PromptDocument =
            serde_json::from_value(config.clone()).map_err(|e| invalid(e.to_string()))?;
        Ok(ModuleInstance::Prompt(Arc::new(DocumentPrompt::new(
            document,
        )?)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc_with_template(template: &str) -> PromptDocument {
        PromptDocument {
            fragments: vec![PromptFragment {
                id: "f1".into(),
                content: FragmentContent::Template(template.into()),
                source: PromptOrigin {
                    kind: "test".into(),
                    reference: "test".into(),
                    version: "1".into(),
                    location: None,
                },
            }],
            variable_schema: json!({
                "type": "object",
                "properties": {"team": {"type": "string"}},
                "additionalProperties": false
            }),
            values: json!({"team": "support"}),
            separator: "\n\n".into(),
        }
    }

    #[test]
    fn syntax_prevalidation_blocks_constant_folding_and_amplification_in_process() {
        let concat_chain = format!(
            "{{% set s = 'xx' %}}{}{{{{ s[:1] }}}}",
            "{% set s = s ~ s %}".repeat(30)
        );
        let capture_chain = format!(
            "{{% set s = 'xx' %}}{}{{{{ s[:1] }}}}",
            "{% set s %}{{ s }}{{ s }}{% endset %}".repeat(30)
        );
        let range_add_chain = format!(
            "{{% set a = range(4096) %}}{}{{{{ a | list }}}}",
            "{% set a = a + a %}".repeat(20)
        );
        let list_join_chain = format!(
            "{{% set s = 'xx' %}}{}{{{{ s[:1] }}}}",
            "{% set s = [s, s] | join %}".repeat(30)
        );
        let nested_list_chain = format!(
            "{{% set a = [1, 2, 3, 4] %}}{}{{{{ a | tojson }}}}",
            "{% set a = [a, a] %}".repeat(25)
        );
        let big_literal_mul = format!("{{{{ '{}' * 16 }}}}", "x".repeat(512 * 1024));
        let nested_for_amplification = concat!(
            "{% set f = team ~ team %}{% set f = f ~ f %}{% set f = f ~ f %}",
            "{% for g in [f] %}",
            "{% set g = g ~ g %}{% set g = g ~ g %}{% set g = g ~ g %}",
            "{{ g }}",
            "{% endfor %}"
        );
        let loop_previtem_amplification = concat!(
            "{% set f = team ~ team %}{% set f = f ~ f %}{% set f = f ~ f %}",
            "{% for _ in [f, f] %}",
            "{% if loop.previtem is defined %}",
            "{% set g = loop.previtem ~ loop.previtem %}{% set g = g ~ g %}{% set g = g ~ g %}",
            "{{ g }}",
            "{% endif %}",
            "{% endfor %}"
        );

        for template in [
            "{{ 'x' * 1099511627776 }}",
            "{{ team * 1099511627776 }}",
            "{% set huge %}{{ team * 1099511627776 }}{% endset %}{{ huge[:1] }}",
            "{{ (range(100000) * 100000) | sum }}",
            "{% set r = range(4096) %}{% set r = r * 16 %}{{ r | sum }}",
            "{% set huge %}{% for i in range(64) %}{{ team }}{% endfor %}{% endset %}{{ huge }}",
            "{% for i in range(10) %}{{ team * 2 }}{% endfor %}",
            "{% macro d(n, s) %}{% if n == 0 %}{{ s[:1] }}{% else %}{{ d(n-1, s ~ s) }}{% endif %}{% endmacro %}{{ d(30, 'xx') }}",
            "{% set x = range(4096) | join(team) %}{{ x }}",
            "{% set x = team | indent(256) %}{{ x }}",
            "{% set x = team | e | e | e %}{{ x }}",
            big_literal_mul.as_str(),
            nested_for_amplification,
            loop_previtem_amplification,
            concat_chain.as_str(),
            capture_chain.as_str(),
            range_add_chain.as_str(),
            list_join_chain.as_str(),
            nested_list_chain.as_str(),
        ] {
            let doc = doc_with_template(template);
            assert!(
                validate_syntax(&doc).is_err(),
                "expected syntax prevalidation to reject: {template}"
            );
        }

        let too_many_tokens = doc_with_template(&"{{ team }}".repeat(1500));
        assert!(validate_syntax(&too_many_tokens).is_err());

        for runtime_rejected in [
            "{{ 'x' | indent(1099511627776) }}",
            "{{ '%1099511627776s' | format('x') }}",
            "{{ [1] | batch(1099511627776) }}",
            "{{ [1] | slice(1099511627776) }}",
            "{% for i in range(100000) %}{{ i }}{% endfor %}",
        ] {
            let doc = doc_with_template(runtime_rejected);
            assert!(
                render_document(&doc, &PromptVariables::default(), &[]).is_err(),
                "expected runtime rejection for: {runtime_rejected}"
            );
        }

        // Extreme i64 range bounds must never overflow or panic (computed via i128).
        let extreme_range = doc_with_template(
            "{{ range(-9223372036854775808, 9223372036854775807, 4611686018427387904) }}",
        );
        let extreme_out =
            render_document(&extreme_range, &PromptVariables::default(), &[]).unwrap();
        assert_eq!(
            extreme_out.text,
            "[-9223372036854775808, -4611686018427387904, 0, 4611686018427387904]"
        );

        let valid = doc_with_template(
            "{% set x %}{{ team * 2 }}{% endset %}{{ x[:3] }} {{ range(5)|sum }}",
        );
        let rendered = render_document(
            &valid,
            &PromptVariables(BTreeMap::from([("team".into(), json!("proof"))])),
            &[],
        )
        .unwrap();
        assert_eq!(rendered.text, "pro 10");

        let legit_filters =
            doc_with_template("{{ tools | join(', ') }} | {{ team | indent(2) | upper }}");
        let rendered = render_document(
            &legit_filters,
            &PromptVariables(BTreeMap::from([("team".into(), json!("a\nb"))])),
            &["inspect".into(), "skill".into()],
        )
        .unwrap();
        assert_eq!(rendered.text, "inspect, skill | A\n  B");
    }
}
