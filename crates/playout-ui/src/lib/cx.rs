//! Class name joining: the port of lib/cx.ts. Components use the [`cx!`](crate::cx) macro (it takes `&str`, `String`
//! and `Option`s of either); [`cx`] is the same thing for a list built at run time.

pub use crate::cx;
use crate::react::push_class;

/// Join class names, skipping falsy entries: `cx(&[Some("btn"), focused.then_some("is-focused"), class_name])`.
pub fn cx(parts: &[Option<&str>]) -> String {
    let mut out = String::new();
    for part in parts {
        push_class(&mut out, part);
    }
    out
}
