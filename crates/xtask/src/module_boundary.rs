//! Fast source check for explicit paths crossing a module boundary.
//!
//! Combine production configurations, then repeat with unit tests included.
//! Check descendants together with
//! their parent, so moving a back edge into a helper cannot bypass the rule.
//! Follow named reexports as well as their visible paths. Compiler resolution
//! is still needed for method calls, globs, generated code and type aliases.
#![allow(clippy::unwrap_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use syn::visit::{self, Visit};
use syn::{Attribute, Item, Meta, UseTree};

type Graph<'a> = BTreeMap<&'a str, BTreeSet<&'a str>>;

pub(crate) fn cycle(graph: &Graph<'_>) -> Option<String> {
    for &root in graph.keys() {
        let mut pending = vec![(root, vec![root])];
        let mut seen = BTreeSet::new();
        while let Some((node, path)) = pending.pop() {
            if !seen.insert(node) {
                continue;
            }
            for &dependency in graph.get(node).into_iter().flatten() {
                let mut next = path.clone();
                next.push(dependency);
                if dependency == root {
                    return Some(next.join(" -> "));
                }
                pending.push((dependency, next));
            }
        }
    }
    None
}

type Names = Vec<String>;

#[derive(Default)]
struct Modules {
    // Test targets always include their test bodies. Other targets are checked both ways.
    include_tests: bool,
    names: BTreeSet<Names>,
    // A function or constant can be the final value, never a path qualifier.
    items: BTreeMap<Names, bool>,
    reexports: BTreeMap<Names, BTreeSet<Names>>,
    references: BTreeSet<(Names, Names)>,
}

impl Modules {
    fn edges(&self) -> BTreeSet<(&[String], &str, &str)> {
        let mut edges = BTreeSet::new();
        for (source, reference) in &self.references {
            let mut pending = vec![reference];
            let mut seen = BTreeSet::new();
            while let Some(destination) = pending.pop() {
                if !seen.insert(destination) {
                    continue;
                }
                // A parent can forward a named item from one of its children.
                // Record the path written by the caller and follow the binding.
                for i in 2..=destination.len() {
                    if let Some(exports) = self.reexports.get(&destination[..i]) {
                        pending.extend(exports);
                    }
                }
                let common = source
                    .iter()
                    .zip(destination)
                    .take_while(|(a, b)| a == b)
                    .count();
                let Some(next) = destination.get(common) else {
                    continue;
                };
                let key = &destination[..=common];
                let from = source.get(common).map_or("@root", String::as_str);
                let to = if self.names.contains(key) {
                    next.as_str()
                } else if self
                    .items
                    .get(key)
                    .is_some_and(|&ty| ty || destination.len() == key.len())
                {
                    "@root"
                } else {
                    continue;
                };
                if from != to {
                    edges.insert((&source[..common], from, to));
                }
            }
        }
        edges
    }

    fn cycles(&self) -> Vec<String> {
        let mut scopes = BTreeMap::<&[String], Graph<'_>>::new();
        for (scope, from, to) in self.edges() {
            scopes
                .entry(scope)
                .or_default()
                .entry(from)
                .or_default()
                .insert(to);
        }
        scopes
            .into_iter()
            .filter_map(|(scope, graph)| {
                cycle(&graph).map(|path| format!("{}: {path}", scope.join("::")))
            })
            .collect()
    }

    fn file(&mut self, path: &Path, here: Names) {
        let text =
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let file = syn::parse_file(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let parent = path.parent().unwrap();
        let dir = match path.file_stem().unwrap().to_str().unwrap() {
            "mod" => parent.to_owned(),
            _ if here.len() == 1 => parent.to_owned(),
            stem => parent.join(stem),
        };
        Scope {
            all: self,
            here,
            dir: &dir,
            parent,
        }
        .visit_file(&file);
    }
}

struct Scope<'a> {
    all: &'a mut Modules,
    here: Names,
    dir: &'a Path,
    parent: &'a Path,
}

impl Scope<'_> {
    fn reference(&mut self, path: &[String], alias: Option<&syn::Ident>) {
        let mut target = self.here.clone();
        for segment in path {
            match segment.as_str() {
                "crate" => target.truncate(1),
                "self" => (),
                "super" => {
                    target.pop();
                }
                _ => target.push(segment.clone()),
            }
        }
        // `use a::types::{self, Bar}` binds `types`; `self as api` binds `api`.
        let binding = match alias {
            Some(name) if name == "self" => target.last().cloned(),
            other => other.map(ToString::to_string),
        };
        if let Some(name) = binding {
            let mut exposed = self.here.clone();
            exposed.push(name);
            self.all
                .reexports
                .entry(exposed)
                .or_default()
                .insert(target.clone());
        }
        self.all.references.insert((self.here.clone(), target));
    }

    fn imports(&mut self, path: &mut Names, tree: &UseTree, public: bool) {
        let (leaf, name) = match tree {
            UseTree::Path(p) => {
                path.push(p.ident.to_string());
                self.imports(path, &p.tree, public);
                path.pop();
                return;
            }
            UseTree::Group(group) => {
                for t in &group.items {
                    self.imports(path, t, public);
                }
                return;
            }
            UseTree::Glob(_) => {
                self.reference(path, None);
                return;
            }
            UseTree::Name(n) => (&n.ident, &n.ident),
            UseTree::Rename(r) => (&r.ident, &r.rename),
        };
        path.push(leaf.to_string());
        self.reference(path, public.then_some(name));
        path.pop();
    }
}

fn test_only(attrs: &[Attribute]) -> bool {
    fn needs_test(meta: &Meta) -> bool {
        let Meta::List(list) = meta else {
            return meta.path().is_ident("test");
        };
        let parse = syn::punctuated::Punctuated::<Meta, syn::Token![,]>::parse_terminated;
        list.path.is_ident("all")
            && list
                .parse_args_with(parse)
                .is_ok_and(|items| items.iter().any(needs_test))
    }
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|s| s.ident == "test")
            || attr.path().is_ident("cfg")
                && attr.parse_args::<Meta>().is_ok_and(|cfg| needs_test(&cfg))
    })
}

impl<'ast> Visit<'ast> for Scope<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        let (attrs, name) = match item {
            Item::Mod(m) => (&m.attrs, None),
            Item::Use(u) => (&u.attrs, None),
            Item::Fn(f) => (&f.attrs, Some(&f.sig.ident)),
            Item::Impl(i) => (&i.attrs, None),
            Item::Struct(it) => (&it.attrs, Some(&it.ident)),
            Item::Const(it) => (&it.attrs, Some(&it.ident)),
            Item::Enum(it) => (&it.attrs, Some(&it.ident)),
            Item::Static(it) => (&it.attrs, Some(&it.ident)),
            Item::Trait(it) => (&it.attrs, Some(&it.ident)),
            Item::Type(it) => (&it.attrs, Some(&it.ident)),
            Item::Union(it) => (&it.attrs, Some(&it.ident)),
            _ => return visit::visit_item(self, item),
        };
        if self.all.include_tests || !test_only(attrs) {
            if let Some(name) = name {
                let mut declared = self.here.clone();
                declared.push(name.to_string());
                let ty = !matches!(item, Item::Fn(_) | Item::Const(_) | Item::Static(_));
                self.all.items.insert(declared, ty);
            }
            visit::visit_item(self, item);
        }
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        let name = module.ident.to_string();
        let mut here = self.here.clone();
        here.push(name.clone());
        self.all.names.insert(here.clone());
        let dir = self.dir.join(&name);
        if let Some((_, body)) = &module.content {
            let mut scope = Scope {
                all: self.all,
                here,
                dir: &dir,
                parent: &dir,
            };
            for item in body {
                scope.visit_item(item);
            }
            return;
        }
        let mut file = dir.with_extension("rs");
        if let Some(attr) = module.attrs.iter().find(|a| a.path().is_ident("path")) {
            if let Meta::NameValue(value) = &attr.meta
                && let syn::Expr::Lit(expr) = &value.value
                && let syn::Lit::Str(path) = &expr.lit
            {
                file = self.parent.join(path.value());
            }
        } else if !file.exists() {
            file = dir.join("mod.rs");
        }
        self.all.file(&file, here);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        if item.leading_colon.is_none() {
            self.imports(
                &mut Vec::new(),
                &item.tree,
                !matches!(item.vis, syn::Visibility::Inherited),
            );
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if path.segments.len() > 1 && path.leading_colon.is_none() {
            self.reference(
                &path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect::<Vec<_>>(),
                None,
            );
        }
        visit::visit_path(self, path);
    }
}

#[test]
fn explicit_sibling_dependencies_are_acyclic() {
    check_workspace_modules(false);
}

#[test]
fn unit_tests_and_fixtures_keep_sibling_dependencies_acyclic() {
    check_workspace_modules(true);
}

fn check_workspace_modules(include_unit_tests: bool) {
    let mut modules = Modules::default();
    for package in &crate::metadata::workspace().packages {
        for target in &package.targets {
            // Distinguish library, binary and test roots even if their names coincide.
            let id = if target.kind.iter().any(|k| k == "lib") {
                package.name.clone()
            } else {
                format!(
                    "{}[{}:{}]",
                    package.name,
                    target.kind.join("+"),
                    target.name
                )
            };
            modules.include_tests =
                include_unit_tests || target.kind.iter().any(|k| k == "test" || k == "bench");
            modules.file(&target.src_path, vec![id]);
        }
    }
    let cycles = modules.cycles();
    assert!(cycles.is_empty(), "sibling cycles:\n{}", cycles.join("\n"));
}

#[test]
fn follows_grouped_imports_and_sibling_subtrees_but_ignores_test_code() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("lib.rs");
    std::fs::write(
        &lib,
        r#"
        mod left {
            mod nested { use super::super::{right::{Item as Other, self}}; }
        }
        #[path = "other.rs"]
        mod right;
        mod leaf {
            #[cfg(all(unix, test))] mod helpers { use crate::right::*; }
            #[test] fn fixture() { super::right::call() }
        }
    "#,
    )
    .unwrap();
    let other = tmp.path().join("other.rs");
    let scan = |source| {
        std::fs::write(&other, source).unwrap();
        let mut modules = Modules::default();
        modules.file(&lib, vec!["fixture".into()]);
        modules.cycles()
    };
    assert!(scan("pub use super::leaf::*;").is_empty());
    assert_eq!(
        scan("mod child { fn f() { crate::left::call(); } }"),
        ["fixture: left -> right -> left"]
    );
}

#[test]
fn tracks_the_original_binding_and_its_reexport_path() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("lib.rs");
    std::fs::write(
        &lib,
        r#"
        mod left {
            pub struct Options { pub field: super::right::Field }
        }
        pub use left::{Options as Flags};
        mod right {
            pub use third_party::Field;
            pub fn show(_: super::Flags) {}
        }
    "#,
    )
    .unwrap();
    let mut modules = Modules::default();
    modules.file(&lib, vec!["fixture".into()]);
    assert_eq!(modules.cycles(), ["fixture: left -> right -> left"]);
}

#[test]
fn tracks_grouped_self_reexports_under_their_bound_names() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("lib.rs");
    for (import, name) in [
        ("left::{types, types::Bar}", "types"),
        ("left::types::{self, Bar}", "types"),
        ("left::types::{self as api, Bar}", "api"),
    ] {
        std::fs::write(
            &lib,
            format!(
                r#"
                mod left {{
                    pub mod types {{ pub struct Foo; pub struct Bar; }}
                    pub fn run() {{ super::right::call(None); }}
                }}
                pub use {import};
                mod right {{ pub fn call(_: Option<super::{name}::Foo>) {{}} }}
                "#
            ),
        )
        .unwrap();
        let mut modules = Modules::default();
        modules.file(&lib, vec!["fixture".into()]);
        assert_eq!(
            modules.cycles(),
            ["fixture: left -> right -> left"],
            "{import}"
        );
    }
}

#[test]
fn includes_parent_items_but_distinguishes_qualified_paths_from_functions() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = tmp.path().join("lib.rs");
    let scan = |src: &str| {
        std::fs::write(&lib, src).unwrap();
        let mut modules = Modules::default();
        modules.file(&lib, vec!["fixture".into()]);
        modules.cycles()
    };
    assert_eq!(
        scan(
            r#"
        trait Source {}
        mod adapter {
            pub struct Local;
            impl super::Source for Local {}
        }
        fn build() -> impl Source { adapter::Local }
    "#
        ),
        ["fixture: @root -> adapter -> @root"]
    );
    assert!(
        scan(
            r#"
        fn settings() {}
        pub use dependency::settings;
        mod view { pub fn show(_: super::settings::Entry) {} }
        pub use view::show;
    "#
        )
        .is_empty()
    );
}

#[test]
fn binaries_resolve_modules_from_the_entry_file_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let bin = tmp.path().join("tool.rs");
    std::fs::write(&bin, "mod task; fn helper() {} fn main() { task::run(); }").unwrap();
    std::fs::write(
        tmp.path().join("task.rs"),
        "pub fn run() { crate::helper(); }",
    )
    .unwrap();
    let mut modules = Modules::default();
    modules.file(&bin, vec!["tool".into()]);
    assert_eq!(modules.cycles(), ["tool: @root -> task -> @root"]);
}

#[test]
fn integration_helpers_are_checked_together_with_their_tests() {
    let tmp = tempfile::tempdir().unwrap();
    let entry = tmp.path().join("main.rs");
    std::fs::write(
        &entry,
        r#"
        mod common { pub fn setup() {} #[test] fn baseline() { super::app::read(); } }
        mod app { pub fn read() {} fn start() { super::common::setup(); } }
    "#,
    )
    .unwrap();
    let mut modules = Modules {
        include_tests: true,
        ..Modules::default()
    };
    modules.file(&entry, vec!["suite".into()]);
    assert_eq!(modules.cycles(), ["suite: app -> common -> app"]);
}

#[test]
fn includes_unit_back_edges_only_in_the_test_scan() {
    let temp = tempfile::tempdir().unwrap();
    let lib = temp.path().join("lib.rs");
    std::fs::write(
        &lib,
        r#"
        mod storage {
            pub fn append() {}
            #[cfg(all(test, unix))]
            mod fixture { fn open() { crate::application::run(); } }
        }
        mod application {
            pub fn run() { super::storage::append(); }
        }
    "#,
    )
    .unwrap();
    let scan = |include_tests| {
        let mut modules = Modules {
            include_tests,
            ..Modules::default()
        };
        modules.file(&lib, vec!["fixture".into()]);
        modules.cycles()
    };
    assert!(scan(false).is_empty());
    assert_eq!(
        scan(true),
        ["fixture: application -> storage -> application"]
    );
}
