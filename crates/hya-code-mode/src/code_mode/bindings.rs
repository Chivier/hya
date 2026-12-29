//! Keeps a script's top-level bindings for later calls in the session.
//!
//! A script runs as the body of an async function, so its declarations would end with it.
//! Top-level declarations become assignments to global names, and function declarations move
//! to a script of their own, which keeps them hoisted. Edits never add or remove a line.
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};
use oxc_syntax::scope::ScopeFlags;

/// Names of host helpers, built-ins and refused globals. A script may shadow them for one call,
/// but a later call must find the original.
const RESERVED: &[&str] = &[
    "ALL_TOOLS",
    "agent",
    "agents",
    "args",
    "artifact",
    "console",
    "describeNamespace",
    "describeTool",
    "models",
    "searchTools",
    "text",
    "tools",
    "AggregateError",
    "Array",
    "ArrayBuffer",
    "Atomics",
    "BigInt",
    "BigInt64Array",
    "BigUint64Array",
    "Boolean",
    "DOMException",
    "DataView",
    "Date",
    "Error",
    "EvalError",
    "FinalizationRegistry",
    "Float16Array",
    "Float32Array",
    "Float64Array",
    "Function",
    "Infinity",
    "Int16Array",
    "Int32Array",
    "Int8Array",
    "InternalError",
    "Iterator",
    "JSON",
    "Map",
    "Math",
    "NaN",
    "Number",
    "Object",
    "Promise",
    "Proxy",
    "RangeError",
    "ReferenceError",
    "Reflect",
    "RegExp",
    "Set",
    "SharedArrayBuffer",
    "String",
    "Symbol",
    "SyntaxError",
    "TypeError",
    "URIError",
    "Uint16Array",
    "Uint32Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "WeakMap",
    "WeakRef",
    "WeakSet",
    "arguments",
    "decodeURI",
    "decodeURIComponent",
    "encodeURI",
    "encodeURIComponent",
    "escape",
    "eval",
    "globalThis",
    "isFinite",
    "isNaN",
    "parseFloat",
    "parseInt",
    "performance",
    "queueMicrotask",
    "undefined",
    "unescape",
];

pub(super) const UNAVAIL: &[&str] = &[
    "require",
    "import",
    "process",
    "Bun",
    "fetch",
    "setTimeout",
    "setInterval",
    "setImmediate",
    "Buffer",
    "module",
    "exports",
    "__dirname",
    "__filename",
];

fn reserved(name: &str) -> bool {
    RESERVED.contains(&name) || UNAVAIL.contains(&name)
}

#[derive(Default)]
pub(super) struct Bindings {
    /// Text to insert at a source offset, in order.
    pub(super) insert: Vec<(u32, String)>,
    pub(super) blank: Vec<Span>,
    /// Function declarations that run as a global script before the body.
    pub(super) functions: Vec<Span>,
    /// Names that exist, as `undefined` unless set earlier, before the body runs.
    pub(super) declared: Vec<String>,
    /// Shadowed names that end with the call.
    pub(super) local: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Place {
    Statement,
    ForInit,
    ForHead,
}

struct Rewriter<'t> {
    text: &'t str,
    out: Bindings,
}

fn names(pattern: &BindingPattern<'_>, out: &mut Vec<String>) {
    match pattern {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.to_string()),
        BindingPattern::ObjectPattern(o) => {
            o.properties.iter().for_each(|p| names(&p.value, out));
            if let Some(rest) = &o.rest {
                names(&rest.argument, out);
            }
        }
        BindingPattern::ArrayPattern(a) => {
            a.elements.iter().flatten().for_each(|p| names(p, out));
            if let Some(rest) = &a.rest {
                names(&rest.argument, out);
            }
        }
        BindingPattern::AssignmentPattern(a) => names(&a.left, out),
    }
}

pub(super) fn rewrite(body: &FunctionBody<'_>, text: &str) -> Bindings {
    let mut rw = Rewriter {
        text,
        out: Bindings::default(),
    };
    let Some(first) = body.statements.first() else {
        return rw.out;
    };
    let mut functions = Vec::new();
    let mut lexical = Vec::new();
    for st in &body.statements {
        match st {
            Statement::VariableDeclaration(d) if !d.declare && d.kind.is_lexical() => {
                rw.declaration(d, Place::Statement, &mut lexical);
            }
            Statement::FunctionDeclaration(f) if !f.declare && f.body.is_some() => {
                if let Some(id) = &f.id {
                    functions.push((id.name.to_string(), f.span));
                }
            }
            Statement::ClassDeclaration(c) if !c.declare => {
                if let Some(id) = &c.id {
                    if reserved(id.name.as_str()) {
                        rw.out.local.push(id.name.to_string());
                    } else {
                        rw.put(c.span.start, format!("void({} = ", id.name));
                        rw.put(c.span.end, ");".into());
                        lexical.push(id.name.to_string());
                    }
                }
            }
            _ => rw.visit_statement(st),
        }
    }
    // Shadowed variables stay in the function that wraps the script.
    let (vars, shadowed): (Vec<_>, Vec<_>) = std::mem::take(&mut rw.out.declared)
        .into_iter()
        .partition(|n| !reserved(n));
    rw.out.declared = vars;
    let (lexical, more): (Vec<_>, Vec<_>) = lexical.into_iter().partition(|n| !reserved(n));
    if !body.directives.is_empty() {
        // Strict code cannot create a global by assignment.
        rw.out.declared.extend(lexical);
    }
    let mut prologue = String::new();
    for n in shadowed.into_iter().chain(more) {
        if !rw.out.local.contains(&n) {
            prologue.push_str(&format!("var {n};"));
            rw.out.local.push(n);
        }
    }
    rw.out.local.extend(
        functions
            .iter()
            .map(|(n, _)| n)
            .filter(|n| reserved(n))
            .cloned(),
    );
    for (name, span) in functions {
        if rw.out.local.is_empty() {
            rw.put(span.start, ";".into());
            rw.out.blank.push(span);
            rw.out.functions.push(span);
        } else if !reserved(&name) {
            // The function may read a shadowed name, so it stays next to it.
            prologue.push_str(&format!("globalThis.{name}={name};"));
        }
    }
    if !prologue.is_empty() {
        rw.out.insert.insert(0, (first.span().start, prologue));
    }
    rw.out.insert.sort_by_key(|(at, _)| *at);
    rw.out
}

impl Rewriter<'_> {
    fn put(&mut self, at: u32, text: String) {
        self.out.insert.push((at, text));
    }

    fn declaration(
        &mut self,
        d: &VariableDeclaration<'_>,
        place: Place,
        declared: &mut Vec<String>,
    ) {
        if d.kind.is_using() {
            return;
        }
        let Some(first) = d.declarations.first() else {
            return;
        };
        self.out
            .blank
            .push(Span::new(d.span.start, first.span.start));
        if place == Place::Statement {
            // An expression that starts with a word cannot join the previous line.
            self.put(d.span.start, "void".into());
        }
        for v in &d.declarations {
            names(&v.id, declared);
            if place == Place::ForHead {
                continue;
            }
            self.put(v.span.start, "(".into());
            let unset = v.init.is_none() && d.kind.is_lexical();
            self.put(v.span.end, if unset { " = void 0)" } else { ")" }.into());
        }
        if place == Place::Statement && !self.text[..d.span.end as usize].ends_with(';') {
            self.put(d.span.end, ";".into());
        }
    }

    fn var(&mut self, d: &VariableDeclaration<'_>, place: Place) {
        if d.kind.is_var() && !d.declare {
            let mut declared = std::mem::take(&mut self.out.declared);
            self.declaration(d, place, &mut declared);
            self.out.declared = declared;
        }
    }

    fn head(&mut self, left: &ForStatementLeft<'_>) {
        if let ForStatementLeft::VariableDeclaration(d) = left {
            self.var(d, Place::ForHead);
        }
    }
}

/// `var` belongs to the whole script, also inside blocks and loops.
impl<'a> Visit<'a> for Rewriter<'_> {
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &Class<'a>) {}
    fn visit_expression(&mut self, _: &Expression<'a>) {}
    fn visit_variable_declaration(&mut self, d: &VariableDeclaration<'a>) {
        self.var(d, Place::Statement);
    }
    fn visit_for_statement(&mut self, st: &ForStatement<'a>) {
        if let Some(ForStatementInit::VariableDeclaration(d)) = &st.init {
            self.var(d, Place::ForInit);
        }
        self.visit_statement(&st.body);
    }
    fn visit_for_in_statement(&mut self, st: &ForInStatement<'a>) {
        self.head(&st.left);
        self.visit_statement(&st.body);
    }
    fn visit_for_of_statement(&mut self, st: &ForOfStatement<'a>) {
        self.head(&st.left);
        self.visit_statement(&st.body);
    }
    fn visit_ts_module_declaration(&mut self, _: &TSModuleDeclaration<'a>) {}
    fn visit_block_statement(&mut self, st: &BlockStatement<'a>) {
        walk::walk_block_statement(self, st);
    }
}
