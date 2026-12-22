//! Environments of named bindings, ported from miniwdl's `WDL.Env.Bindings`.
//!
//! An environment is an immutable linked list, newest binding first. Binding a
//! name that's already bound shadows the older binding; iteration skips shadowed
//! bindings. Names may be dotted (`call.output`), which forms namespaces.

use std::collections::HashSet;
use std::rc::Rc;

#[derive(Debug)]
struct Node<T> {
    name: String,
    value: T,
    next: Option<Rc<Node<T>>>,
}

#[derive(Debug)]
pub struct Bindings<T> {
    head: Option<Rc<Node<T>>>,
}

impl<T> Clone for Bindings<T> {
    fn clone(&self) -> Self {
        Bindings {
            head: self.head.clone(),
        }
    }
}

impl<T> Default for Bindings<T> {
    fn default() -> Self {
        Bindings { head: None }
    }
}

impl<T: Clone> Bindings<T> {
    pub fn new() -> Self {
        Bindings::default()
    }

    /// A new environment with `name` bound on top of this one.
    pub fn bind(&self, name: impl Into<String>, value: T) -> Self {
        Bindings {
            head: Some(Rc::new(Node {
                name: name.into(),
                value,
                next: self.head.clone(),
            })),
        }
    }

    /// Bindings in order, newest first, skipping shadowed ones.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &T)> {
        let mut seen = HashSet::new();
        let mut pos = self.head.as_deref();
        std::iter::from_fn(move || {
            while let Some(node) = pos {
                pos = node.next.as_deref();
                if seen.insert(node.name.as_str()) {
                    return Some((node.name.as_str(), &node.value));
                }
            }
            None
        })
    }

    pub fn is_empty(&self) -> bool {
        self.head.is_none()
    }

    pub fn resolve(&self, name: &str) -> Option<&T> {
        let mut pos = self.head.as_deref();
        while let Some(node) = pos {
            if node.name == name {
                return Some(&node.value);
            }
            pos = node.next.as_deref();
        }
        None
    }

    pub fn has_binding(&self, name: &str) -> bool {
        self.resolve(name).is_some()
    }

    /// Whether some binding is named `namespace.<something>`.
    pub fn has_namespace(&self, namespace: &str) -> bool {
        let prefix = if namespace.ends_with('.') {
            namespace.to_string()
        } else {
            format!("{namespace}.")
        };
        let mut pos = self.head.as_deref();
        while let Some(node) = pos {
            if node.name.starts_with(&prefix) {
                return true;
            }
            pos = node.next.as_deref();
        }
        false
    }

    /// Rebuild the environment from the visible bindings, keeping their order and
    /// transforming or dropping each.
    pub fn map<S: Clone>(&self, mut f: impl FnMut(&str, &T) -> Option<(String, S)>) -> Bindings<S> {
        let items: Vec<(String, S)> = self.iter().filter_map(|(n, v)| f(n, v)).collect();
        let mut ans = Bindings::new();
        for (name, value) in items.into_iter().rev() {
            ans = ans.bind(name, value);
        }
        ans
    }

    pub fn filter(&self, mut pred: impl FnMut(&str, &T) -> bool) -> Self {
        self.map(|n, v| pred(n, v).then(|| (n.to_string(), v.clone())))
    }

    /// The bindings under `namespace.`, with that prefix removed.
    pub fn enter_namespace(&self, namespace: &str) -> Self {
        let prefix = format!("{}.", namespace.trim_end_matches('.'));
        self.map(|n, v| {
            n.strip_prefix(&prefix)
                .map(|rest| (rest.to_string(), v.clone()))
        })
    }

    /// The bindings with `namespace.` prefixed to each name.
    pub fn wrap_namespace(&self, namespace: &str) -> Self {
        let prefix = format!("{}.", namespace.trim_end_matches('.'));
        self.map(|n, v| Some((format!("{prefix}{n}"), v.clone())))
    }

    /// `self`'s visible bindings on top of `rest` (miniwdl's `Env.merge(self, rest)`).
    pub fn merge(&self, rest: &Self) -> Self {
        let items: Vec<(&str, &T)> = self.iter().collect();
        let mut ans = rest.clone();
        for (name, value) in items.into_iter().rev() {
            ans = ans.bind(name, value.clone());
        }
        ans
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadowing_and_namespaces() {
        let env = Bindings::new()
            .bind("x", 1)
            .bind("call.out", 2)
            .bind("x", 3);
        assert_eq!(env.resolve("x"), Some(&3));
        let names: Vec<&str> = env.iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["x", "call.out"]);
        assert!(env.has_namespace("call"));
        assert!(!env.has_namespace("x"));
        let inner = env.enter_namespace("call");
        assert_eq!(inner.resolve("out"), Some(&2));
        let wrapped = inner.wrap_namespace("c2");
        assert_eq!(wrapped.resolve("c2.out"), Some(&2));
        let merged = wrapped.merge(&env);
        let names: Vec<&str> = merged.iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["c2.out", "x", "call.out"]);
    }
}
