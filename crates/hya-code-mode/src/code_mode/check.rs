//! Checks a script before it runs, erases its types and prepares its bindings.
use std::{collections::HashSet, fmt::Write as _};

use hya_domain::domain::ToolSchema;
use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::{ParseOptions, Parser};
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::{operator::UnaryOperator, scope::ScopeFlags};
use serde_json::Value;

use super::bindings::{self, UNAVAIL};
use crate::tool::declaration::identifier as tool_id;

pub(super) const PFX: &str = "(async function() {";

pub(super) const SFX: &str = "\n})()";

pub(super) const AGENT_KEYS: &[&str] = &[
    "agent",
    "prompt",
    "description",
    "result",
    "model",
    "effort",
    "timeout_secs",
];

pub(super) const AGENT_REQ: &[&str] = &["agent", "prompt"];

pub(super) const JUDGE_KEYS: &[&str] = &["state", "questions"];

pub(super) const SCRIPT_TOOL_METHODS: &[&str] = &["search", "call", "call_async", "get_result"];

pub(super) const CLASS_MODS: &str = "TypeScript class modifiers (`public`, `private`, `protected`, `readonly`, `override`, `abstract`, parameter properties) change emitted code and are not supported in scripts; use plain class fields";

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Diagnostic {
    pub(super) line: usize,
    pub(super) column: Option<usize>,
    pub(super) message: String,
}

pub(super) struct Checked {
    pub(super) schemas: Vec<ToolSchema>,
    pub(super) javascript: String,
    /// Function declarations of the script, on their own lines.
    pub(super) functions: String,
    /// `var` names of the script.
    pub(super) declared: Vec<String>,
    /// Names that shadow a host helper or a built-in for this call.
    pub(super) local: Vec<String>,
}

pub(super) struct Eraser<'t> {
    text: &'t str,
    blanks: Vec<(u32, u32, bool)>,
    refused: Vec<(u32, String)>,
}

pub(super) struct Checker<'a> {
    starts: &'a [usize],
    scoping: &'a Scoping,
    tools: Vec<(String, &'a Value)>,
    agent_run: bool,
    found: Vec<Diagnostic>,
}

pub(super) fn line_starts(s: &str) -> Vec<usize> {
    let (mut v, mut it) = (vec![0], s.char_indices().peekable());
    while let Some((i, c)) = it.next() {
        if matches!(c, '\r' | '\n' | '\u{2028}' | '\u{2029}')
            && !(c == '\r' && it.peek().is_some_and(|(_, n)| *n == '\n'))
        {
            v.push(i + c.len_utf8());
        }
    }
    v
}

pub(super) fn diag_at(starts: &[usize], off: Option<usize>, message: String) -> Diagnostic {
    let Some(o) = off else {
        return Diagnostic {
            line: 1,
            column: None,
            message,
        };
    };
    let o = o.saturating_sub(PFX.len());
    let line = starts.partition_point(|s| *s <= o);
    Diagnostic {
        line,
        column: Some(o - starts[line - 1]),
        message,
    }
}

pub(super) fn render_diags(script: &str, ds: &[Diagnostic]) -> String {
    let starts = line_starts(script);
    let mut out = String::from(
        "the script was checked before running and made no call; fix it and send it again:",
    );
    for d in ds.iter().take(5) {
        let end = starts.get(d.line).copied().unwrap_or(script.len());
        let l = starts.get(d.line - 1).map_or("", |&s| {
            script[s..end].trim_end_matches(['\n', '\r', '\u{2028}', '\u{2029}'])
        });
        match d.column {
            Some(c) => {
                let _ = write!(
                    out,
                    "\nL{}:{}: {}\n  {l}\n  {}^",
                    d.line,
                    c + 1,
                    d.message,
                    " ".repeat(c)
                );
            }
            None => {
                let _ = write!(out, "\nL{}: {}\n  {l}", d.line, d.message);
            }
        }
    }
    if ds.len() > 5 {
        let _ = write!(out, "\n… {} more", ds.len() - 5);
    }
    out
}

pub(super) fn distance(a: &str, b: &str) -> usize {
    let b: Vec<_> = b.encode_utf16().collect();
    let mut row: Vec<_> = (0..=b.len()).collect();
    for (i, a) in a.encode_utf16().enumerate() {
        let mut d = row[0];
        row[0] = i + 1;
        for (j, &b) in b.iter().enumerate() {
            let u = row[j + 1];
            row[j + 1] = (u + 1).min(row[j] + 1).min(d + usize::from(a != b));
            d = u;
        }
    }
    row[b.len()]
}

pub(super) fn check_script(
    script: &str,
    load: impl FnOnce() -> Vec<ToolSchema>,
    agent_run: bool,
) -> Result<Checked, Vec<Diagnostic>> {
    let (wrapped, starts, alloc) = (
        format!("{PFX}{script}{SFX}"),
        line_starts(script),
        Allocator::default(),
    );
    let parsed = Parser::new(&alloc, &wrapped, SourceType::ts().with_script(true))
        .with_options(ParseOptions {
            parse_regular_expression: true,
            ..Default::default()
        })
        .parse();
    let prog = parsed.program;
    let sem = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&prog);
    let errs = if parsed.errors.is_empty() {
        sem.errors
    } else {
        parsed.errors
    };
    if !errs.is_empty() {
        let mut ds: Vec<_> = errs
            .into_iter()
            .map(|e| {
                diag_at(
                    &starts,
                    e.labels
                        .as_ref()
                        .and_then(|l| l.first())
                        .map(|l| l.offset()),
                    e.to_string(),
                )
            })
            .collect();
        ds.dedup();
        return Err(ds);
    }
    let ok = matches!(
        prog.body.as_slice(),
        [Statement::ExpressionStatement(st)]
            if matches!(&st.expression, Expression::CallExpression(c) if c.arguments.is_empty()
                && matches!(c.callee.without_parentheses(), Expression::FunctionExpression(f)
                    if f.body.as_ref().is_some_and(|b| b.span.end as usize == wrapped.len() - 3)))
    );
    if !ok || !prog.directives.is_empty() {
        return Err(vec![diag_at(
            &starts,
            None,
            "Expected an async function body".into(),
        )]);
    }
    let mut er = Eraser {
        text: &wrapped,
        blanks: Vec::new(),
        refused: Vec::new(),
    };
    er.visit_program(&prog);
    let bound = match prog.body.first() {
        Some(Statement::ExpressionStatement(st)) => match &st.expression {
            Expression::CallExpression(c) => match c.callee.without_parentheses() {
                Expression::FunctionExpression(f) => f.body.as_deref(),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
    .map(|b| bindings::rewrite(b, &wrapped))
    .unwrap_or_default();
    if !er.refused.is_empty() {
        return Err(er
            .refused
            .into_iter()
            .map(|(o, m)| diag_at(&starts, Some(o as usize), m))
            .collect());
    }
    let (mut blank, mut semis, mut erased) = (
        vec![false; wrapped.len()],
        HashSet::new(),
        String::with_capacity(wrapped.len()),
    );
    for &(s, e, st) in &er.blanks {
        blank[s as usize..e as usize].fill(true);
        if st {
            semis.insert(s as usize);
        }
    }
    for sp in &bound.blank {
        if !bound.functions.contains(sp) {
            blank[sp.start as usize..sp.end as usize].fill(true);
        }
    }
    let moved = |o: usize| {
        bound
            .functions
            .iter()
            .any(|sp| (sp.start as usize..sp.end as usize).contains(&o))
    };
    let (mut functions, mut inserts) = (String::new(), bound.insert.iter().peekable());
    for (o, ch) in wrapped.char_indices() {
        while let Some((_, text)) = inserts.next_if(|(at, _)| *at as usize == o) {
            erased.push_str(text);
        }
        let newline = matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}');
        let mut spaces = String::new();
        spaces.extend(std::iter::repeat_n(' ', ch.len_utf8()));
        let shown = if newline {
            ch.to_string()
        } else if semis.contains(&o) {
            format!(";{}", &spaces[1..])
        } else if blank[o] {
            spaces.clone()
        } else {
            ch.to_string()
        };
        // Both texts keep every line, so both report the lines of the script.
        let (mine, other) = if moved(o) {
            (&mut functions, &mut erased)
        } else {
            (&mut erased, &mut functions)
        };
        mine.push_str(&shown);
        if newline {
            other.push(ch);
        } else {
            other.push_str(&spaces);
        }
    }
    if bound.functions.is_empty() {
        functions.clear();
    }
    let schemas = load();
    let tools = schemas
        .iter()
        .flat_map(|s| {
            let id = tool_id(s.name.as_str());
            let mut entries = vec![(id.clone(), &s.input_schema)];
            if id != s.name.as_str() {
                entries.push((s.name.as_str().to_owned(), &s.input_schema));
            }
            entries
        })
        .collect();
    let mut v = Checker {
        starts: &starts,
        scoping: sem.semantic.scoping(),
        tools,
        agent_run,
        found: Vec::new(),
    };
    v.visit_program(&prog);
    if v.found.is_empty() {
        Ok(Checked {
            schemas,
            javascript: erased[PFX.len()..erased.len() - SFX.len()].to_owned(),
            functions,
            declared: bound.declared,
            local: bound.local,
        })
    } else {
        v.found.sort_by_key(|d| (d.line, d.column));
        Err(v.found)
    }
}

impl Eraser<'_> {
    fn put(&mut self, sp: Span, stmt: bool) {
        self.blanks.push((sp.start, sp.end, stmt));
    }
    fn refuse(&mut self, sp: Span, m: &str) {
        self.refused.push((sp.start, m.into()));
    }
    fn marker(&mut self, after: u32) {
        let r = &self.text[after as usize..];
        let sk = r.len() - r.trim_start_matches([' ', '\t', ']']).len();
        if r[sk..].starts_with(['?', '!']) {
            let at = after + sk as u32;
            self.blanks.push((at, at + 1, false));
        }
    }
}

macro_rules! erase_rules {
    ($($fn:ident($ty:ty) => $act:ident $(($msg:expr))?;)*) => {
        $(fn $fn(&mut self, it: &$ty) { erase_rules!(@$act self, it $(, $msg)?); })*
    };
    (@blank $s:ident, $it:ident) => { $s.put($it.span, false); };
    (@stmt $s:ident, $it:ident) => { $s.put($it.span, true); };
    (@refuse $s:ident, $it:ident, $m:expr) => { $s.refuse($it.span, $m); };
    (@noop $s:ident, $it:ident) => { let _ = $it; };
    (@decl_or $s:ident, $it:ident, $m:expr) => { if $it.declare { $s.put($it.span, true); } else { $s.refuse($it.span, $m); } };
    (@tail $s:ident, $it:ident) => { $s.put(Span::new($it.expression.span().end, $it.span.end), false); $s.visit_expression(&$it.expression); };
}

impl<'a> Visit<'a> for Eraser<'_> {
    erase_rules! {
        visit_ts_type_parameter_declaration(TSTypeParameterDeclaration<'a>) => blank;
        visit_ts_type_parameter_instantiation(TSTypeParameterInstantiation<'a>) => blank;
        visit_ts_interface_declaration(TSInterfaceDeclaration<'a>) => stmt;
        visit_ts_type_alias_declaration(TSTypeAliasDeclaration<'a>) => stmt;
        visit_ts_global_declaration(TSGlobalDeclaration<'a>) => stmt;
        visit_ts_index_signature(TSIndexSignature<'a>) => stmt;
        visit_ts_class_implements(TSClassImplements<'a>) => noop;
        visit_ts_module_declaration(TSModuleDeclaration<'a>) => decl_or("`namespace` creates a runtime object and is not supported in scripts; use a plain object");
        visit_ts_enum_declaration(TSEnumDeclaration<'a>) => decl_or("`enum` creates a runtime object and is not supported in scripts; use a plain object or a union of string literals");
        visit_ts_import_equals_declaration(TSImportEqualsDeclaration<'a>) => refuse("`import =` is not supported in scripts");
        visit_ts_export_assignment(TSExportAssignment<'a>) => refuse("`export =` is not supported in scripts");
        visit_ts_namespace_export_declaration(TSNamespaceExportDeclaration<'a>) => refuse("`export as namespace` is not supported in scripts");
        visit_decorator(Decorator<'a>) => refuse("decorators are not supported in scripts");
        visit_accessor_property(AccessorProperty<'a>) => refuse("`accessor` fields are not supported in scripts");
        visit_ts_as_expression(TSAsExpression<'a>) => tail;
        visit_ts_satisfies_expression(TSSatisfiesExpression<'a>) => tail;
    }
    fn visit_ts_type_annotation(&mut self, it: &TSTypeAnnotation<'a>) {
        let b = self.text[..it.span.start as usize].trim_end();
        let s = if b.ends_with(['?', '!']) {
            b.len() - 1
        } else {
            it.span.start as usize
        };
        self.blanks.push((s as u32, it.span.end, false));
    }
    fn visit_ts_type_assertion(&mut self, it: &TSTypeAssertion<'a>) {
        self.put(Span::new(it.span.start, it.expression.span().start), false);
        self.visit_expression(&it.expression);
    }
    fn visit_ts_non_null_expression(&mut self, it: &TSNonNullExpression<'a>) {
        self.put(Span::new(it.span.end - 1, it.span.end), false);
        self.visit_expression(&it.expression);
    }
    fn visit_ts_this_parameter(&mut self, it: &TSThisParameter<'a>) {
        let r = &self.text[it.span.end as usize..];
        let t = r.trim_start();
        let extra = if t.starts_with(',') {
            (r.len() - t.len()) as u32 + 1
        } else {
            0
        };
        self.put(Span::new(it.span.start, it.span.end + extra), false);
    }
    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        if it.declare {
            self.put(it.span, true);
        } else {
            walk::walk_variable_declaration(self, it);
        }
    }
    fn visit_formal_parameter(&mut self, it: &FormalParameter<'a>) {
        if it.accessibility.is_some() || it.readonly || it.r#override {
            return self.refuse(it.span, CLASS_MODS);
        }
        if it.optional && it.type_annotation.is_none() {
            self.marker(it.pattern.span().end);
        }
        walk::walk_formal_parameter(self, it);
    }
    fn visit_function(&mut self, it: &Function<'a>, fl: ScopeFlags) {
        if it.declare || it.r#type == FunctionType::TSDeclareFunction {
            self.put(it.span, true);
        } else {
            walk::walk_function(self, it, fl);
        }
    }
    fn visit_class(&mut self, it: &Class<'a>) {
        if it.declare {
            return self.put(it.span, true);
        }
        if it.r#abstract {
            return self.refuse(it.span, CLASS_MODS);
        }
        if let (Some(f), Some(l)) = (it.implements.first(), it.implements.last())
            && let Some(kw) = self.text[..f.span.start as usize].rfind("implements")
        {
            self.put(Span::new(kw as u32, l.span.end), false);
        }
        walk::walk_class(self, it);
    }
    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        if it.r#type == MethodDefinitionType::TSAbstractMethodDefinition
            || it.accessibility.is_some()
            || it.r#override
        {
            return self.refuse(it.span, CLASS_MODS);
        }
        if it.value.body.is_none() {
            return self.put(it.span, true);
        }
        if it.optional {
            self.marker(it.key.span().end);
        }
        walk::walk_method_definition(self, it);
    }
    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        if it.declare {
            return self.put(it.span, true);
        }
        if it.r#type == PropertyDefinitionType::TSAbstractPropertyDefinition
            || it.accessibility.is_some()
            || it.readonly
            || it.r#override
        {
            return self.refuse(it.span, CLASS_MODS);
        }
        if (it.optional || it.definite) && it.type_annotation.is_none() {
            self.marker(it.key.span().end);
        }
        walk::walk_property_definition(self, it);
    }
}

impl Checker<'_> {
    fn unbound(&self, id: &IdentifierReference<'_>) -> bool {
        id.reference_id
            .get()
            .is_none_or(|r| self.scoping.get_reference(r).symbol_id().is_none())
    }
    fn global(&self, e: &Expression<'_>, n: &str) -> bool {
        matches!(e.without_parentheses(), Expression::Identifier(id) if id.name == n && self.unbound(id))
    }
    fn diag(&mut self, sp: Span, m: String) {
        self.found
            .push(diag_at(self.starts, Some(sp.start as usize), m));
    }
    fn unavail(&mut self, n: &str, sp: Span) {
        let r = if self.agent_run {
            "tools.*, agents.run and models.classify"
        } else {
            "tools.* and models.classify"
        };
        self.diag(sp, format!("`{n}` is not available: a script has no modules, process, network or timers, and reaches the outside only through {r}"));
    }
    fn check_args(
        &mut self,
        call: &str,
        sp: Span,
        lit: &ObjectExpression<'_>,
        keys: &[String],
        req: &[String],
        closed: bool,
    ) {
        let (mut given, mut open) = (Vec::new(), false);
        for p in &lit.properties {
            if let ObjectPropertyKind::ObjectProperty(p) = p
                && !p.computed
            {
                if let Some(n) = p.key.static_name() {
                    given.push(n.into_owned());
                }
            } else {
                open = true;
            }
        }
        let unk: Vec<_> = given
            .iter()
            .filter(|k| !keys.contains(*k))
            .map(String::as_str)
            .collect();
        if closed {
            let args = if keys.is_empty() {
                "no arguments".into()
            } else {
                keys.join(", ")
            };
            for k in &unk {
                self.diag(
                    sp,
                    format!("{call}: unknown argument `{k}`; it takes {args}"),
                );
            }
        }
        if !open {
            let g = if !closed && !unk.is_empty() {
                format!(" (given: {})", unk.join(", "))
            } else {
                String::new()
            };
            for k in req.iter().filter(|k| !given.contains(*k)) {
                self.diag(sp, format!("{call}: missing required argument `{k}`{g}"));
            }
        }
    }

    /// Check the statically knowable portion of `tools.call(name, args)` and
    /// `tools.call_async(name, args)`. A name or arguments known only at
    /// runtime are left to the call itself.
    fn check_dynamic_tool_call(&mut self, c: &CallExpression<'_>, method: &str, sp: Span) {
        if c.arguments.iter().take(2).any(Argument::is_spread) {
            return;
        }
        if c.arguments.len() < 2 {
            self.diag(
                sp,
                format!("tools.{method} expects a tool name and an argument object"),
            );
            return;
        }
        let name = c
            .arguments
            .first()
            .and_then(Argument::as_expression)
            .map(Expression::without_parentheses)
            .and_then(|e| match e {
                Expression::StringLiteral(s) => Some(s.value.as_str()),
                _ => None,
            });
        let Some(name) = name else {
            return;
        };
        let Some((_, schema)) = self.tools.iter().find(|(id, _)| id == name) else {
            self.diag(sp, format!("tools.{method}: unknown tool `{name}`"));
            return;
        };
        let keys: Vec<_> = schema["properties"]
            .as_object()
            .into_iter()
            .flat_map(|p| p.keys().cloned())
            .collect();
        let required: Vec<_> = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if let Some(Expression::ObjectExpression(lit)) = c
            .arguments
            .get(1)
            .and_then(Argument::as_expression)
            .map(Expression::without_parentheses)
        {
            self.check_args(
                &format!("tools.{method}"),
                sp,
                lit,
                &keys,
                &required,
                schema["additionalProperties"] == false,
            );
        }
    }
}

impl<'a> Visit<'a> for Checker<'_> {
    fn visit_ts_type(&mut self, _: &TSType<'a>) {}
    fn visit_unary_expression(&mut self, e: &UnaryExpression<'a>) {
        if e.operator != UnaryOperator::Typeof
            || !matches!(e.argument.without_parentheses(), Expression::Identifier(_))
        {
            walk::walk_unary_expression(self, e);
        }
    }
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        let n = id.name.as_str();
        if self.unbound(id) {
            if UNAVAIL.contains(&n) {
                self.unavail(n, id.span);
            } else if !self.agent_run && matches!(n, "agent" | "agents") {
                self.diag(
                    id.span,
                    format!("`{n}` is not available: child agent execution is not enabled"),
                );
            }
        }
    }
    fn visit_module_declaration(&mut self, d: &ModuleDeclaration<'a>) {
        self.unavail(if d.is_import() { "import" } else { "export" }, d.span());
    }
    fn visit_import_expression(&mut self, e: &ImportExpression<'a>) {
        self.unavail("import", e.span);
        walk::walk_import_expression(self, e);
    }
    fn visit_static_member_expression(&mut self, m: &StaticMemberExpression<'a>) {
        let name = m.property.name.as_str();
        if self.global(&m.object, "tools")
            && !SCRIPT_TOOL_METHODS.contains(&name)
            && !self.tools.iter().any(|(c, _)| c == name)
        {
            let mut sp: Vec<_> = self
                .tools
                .iter()
                .map(|(c, _)| (distance(name, c), c.as_str()))
                .collect();
            sp.sort_by_key(|(d, _)| *d);
            let s = sp
                .into_iter()
                .take(3)
                .map(|(_, c)| format!("tools.{c}"))
                .collect::<Vec<_>>()
                .join(", ");
            let nearest = if s.is_empty() { "(none)" } else { &s };
            self.diag(
                m.property.span,
                format!("tools.{name} does not exist; nearest callable tools: {nearest}"),
            );
        }
        walk::walk_static_member_expression(self, m);
    }
    fn visit_call_expression(&mut self, c: &CallExpression<'a>) {
        if let Expression::StaticMemberExpression(m) = c.callee.without_parentheses()
            && self.global(&m.object, "tools")
            && matches!(m.property.name.as_str(), "call" | "call_async")
            && !self
                .tools
                .iter()
                .any(|(k, _)| k == m.property.name.as_str())
        {
            self.check_dynamic_tool_call(c, m.property.name.as_str(), m.property.span);
        }
        if let Some(Expression::ObjectExpression(lit)) = c
            .arguments
            .first()
            .and_then(Argument::as_expression)
            .map(Expression::without_parentheses)
        {
            let sv = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
            match c.callee.without_parentheses() {
                Expression::Identifier(id)
                    if self.agent_run && id.name == "agent" && self.unbound(id) =>
                {
                    self.check_args("agent", id.span, lit, &sv(AGENT_KEYS), &sv(AGENT_REQ), true);
                }
                Expression::StaticMemberExpression(m) => {
                    let (n, sp) = (m.property.name.as_str(), m.property.span);
                    if self.global(&m.object, "tools")
                        && let Some((_, s)) = self.tools.iter().find(|(k, _)| k == n)
                    {
                        let ks: Vec<_> = s["properties"]
                            .as_object()
                            .into_iter()
                            .flat_map(|p| p.keys().cloned())
                            .collect();
                        let rq: Vec<_> = s["required"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect();
                        self.check_args(
                            &format!("tools.{n}"),
                            sp,
                            lit,
                            &ks,
                            &rq,
                            s["additionalProperties"] == false,
                        );
                    } else if self.agent_run && n == "run" && self.global(&m.object, "agents") {
                        self.check_args(
                            "agents.run",
                            sp,
                            lit,
                            &sv(AGENT_KEYS),
                            &sv(AGENT_REQ),
                            true,
                        );
                    } else if n == "classify" && self.global(&m.object, "models") {
                        self.check_args(
                            "models.classify",
                            sp,
                            lit,
                            &sv(JUDGE_KEYS),
                            &sv(JUDGE_KEYS),
                            true,
                        );
                    }
                }
                _ => {}
            }
        }
        walk::walk_call_expression(self, c);
    }
}
