//! Fast source check for explicit paths crossing a sibling boundary.
//!
//! Combine all production configurations. Check descendants together with
//! their parent, so moving a back edge into a helper cannot bypass the rule.
//! Only the compiler can resolve method calls, generated code and reexports.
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
    names: BTreeSet<Names>,
    references: BTreeSet<(Names, Names)>,
}

impl Modules {
    fn cycles(&self) -> Vec<String> {
        let mut scopes = BTreeMap::<&[String], Graph<'_>>::new();
        for (source, destination) in &self.references {
            let common = source
                .iter()
                .zip(destination)
                .take_while(|(a, b)| a == b)
                .count();
            let (Some(from), Some(to)) = (source.get(common), destination.get(common)) else {
                continue;
            };
            // The next segment must be a declared module, not an item or alias in the parent.
            if self.names.contains(&destination[..=common]) {
                scopes
                    .entry(&source[..common])
                    .or_default()
                    .entry(from)
                    .or_default()
                    .insert(to);
            }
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
            "lib" | "mod" => parent.to_owned(),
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
    fn reference(&mut self, path: &[String]) {
        if !matches!(path.first().map(String::as_str), Some("crate" | "super")) {
            return;
        }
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
        self.all.references.insert((self.here.clone(), target));
    }

    fn imports(&mut self, path: &mut Names, tree: &UseTree) {
        let leaf = match tree {
            UseTree::Path(p) => {
                path.push(p.ident.to_string());
                self.imports(path, &p.tree);
                path.pop();
                return;
            }
            UseTree::Group(group) => {
                for t in &group.items {
                    self.imports(path, t);
                }
                return;
            }
            UseTree::Glob(_) => {
                self.reference(path);
                return;
            }
            UseTree::Name(n) => &n.ident,
            UseTree::Rename(r) => &r.ident,
        };
        path.push(leaf.to_string());
        self.reference(path);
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
        let attrs = match item {
            Item::Mod(m) => &m.attrs,
            Item::Use(u) => &u.attrs,
            Item::Fn(f) => &f.attrs,
            Item::Impl(i) => &i.attrs,
            _ => return visit::visit_item(self, item),
        };
        if !test_only(attrs) {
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
        self.imports(&mut Vec::new(), &item.tree);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if path.segments.len() > 1
            && path
                .segments
                .first()
                .is_some_and(|s| s.ident == "crate" || s.ident == "super")
        {
            self.reference(
                &path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect::<Vec<_>>(),
            );
        }
        visit::visit_path(self, path);
    }
}

#[test]
fn explicit_sibling_dependencies_are_acyclic() {
    let mut modules = Modules::default();
    for dir in crate::sorted_entries(&crate::root().join("crates")).unwrap() {
        let lib = dir.join("src/lib.rs");
        if lib.is_file() {
            modules.file(
                &lib,
                vec![dir.file_name().unwrap().to_str().unwrap().into()],
            );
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
