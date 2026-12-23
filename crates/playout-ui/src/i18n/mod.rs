// <generated-mods> (keep this block; module list is generated)
pub mod follow_settings;
// </generated-mods>

// PlayOut's language in the UI (docs: upstream/src/shared/i18n/EXTRACTION.md): use_t() in components, t() / tv() in
// stores and lib code. Both follow Settings > System > Language at once (follow_settings.rs feeds set_language), no
// restart needed.

use std::fmt;
use std::ops::Deref;

use playout_shared::i18n::{create_translator, resolve_language};

use crate::dom::NodeRef;
use crate::store::{create, StoreApi};

pub use playout_shared::i18n::{
    language_info, languages, LanguageInfo, Translate, TranslateVar, TranslateVars,
};

/// The translator of one language: what `useT()` returned. Cheap to clone; equal when the language is the same (the
/// TS made a new function on every language change, and only then), so components that select it re-render exactly
/// when the language changes.
///
/// It derefs to the shared crate's [`Translate`], so `&t` also fits the `t: &Translate` parameter of the functions in
/// `playout_shared`.
#[derive(Clone)]
pub struct T {
    language: String,
    translate: Translate,
}

impl T {
    /// The translator for `language`, a code PlayOut has (see [`resolve_language`]).
    fn new(language: &str) -> Self {
        Self {
            language: language.to_string(),
            translate: create_translator(language),
        }
    }

    /// `t('namespace.key')`.
    pub fn t(&self, key: &str) -> String {
        (self.translate)(key, None)
    }

    /// `t('namespace.key', { name, count })`.
    pub fn tv(&self, key: &str, vars: TranslateVars) -> String {
        (self.translate)(key, Some(&vars))
    }
}

impl Deref for T {
    type Target = Translate;
    fn deref(&self) -> &Translate {
        &self.translate
    }
}

impl PartialEq for T {
    fn eq(&self, other: &Self) -> bool {
        self.language == other.language
    }
}

impl Eq for T {}

impl fmt::Debug for T {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("T").field(&self.language).finish()
    }
}

/// The state of [`LANGUAGE_STORE`].
#[derive(Debug, Clone, PartialEq)]
pub struct LanguageState {
    /// The language shown (a code PlayOut has).
    pub language: String,
    /// A new translator on every language change, so components that select it re-render.
    pub t: T,
}

impl LanguageState {
    /// The state that shows `language` (already resolved).
    fn of(language: String) -> Self {
        let t = T::new(&language);
        Self { language, t }
    }
}

/// `useLanguageStore`.
pub static LANGUAGE_STORE: StoreApi<LanguageState> =
    create(|| LanguageState::of(resolve_language(None)));

/// `useLanguageStore(selector)`.
pub fn use_language_store<S: PartialEq + 'static>(
    selector: impl Fn(&LanguageState) -> S + 'static,
) -> S {
    LANGUAGE_STORE.use_select(selector)
}

/// Show `code` (resolved to a language PlayOut has; '' = English until the backend has picked one).
pub fn set_language(code: &str) {
    let language = resolve_language(Some(code));
    if LANGUAGE_STORE.with(|s| s.language == language) {
        return;
    }
    LANGUAGE_STORE.replace_state(LanguageState::of(language.clone()));
    // Screen readers and the browser's own text (spell check, hyphenation) follow the page's language. (Does nothing
    // without a page: the `typeof document` check of the original.)
    NodeRef::html().set_attr("lang", &language);
}

/// The language shown now, for code outside components.
pub fn current_language() -> String {
    LANGUAGE_STORE.with(|s| s.language.clone())
}

/// The language shown, for components (re-renders when it changes).
pub fn use_language() -> String {
    use_language_store(|s| s.language.clone())
}

/// The translator for components: `let t = use_t();` then `t.t("namespace.key")` or
/// `t.tv("namespace.key", translate_vars! { "name" => name })`. The component re-renders when the language changes.
pub fn use_t() -> T {
    use_language_store(|s| s.t.clone())
}

/// Translate outside components (stores, toasts from lib code, text built in event handlers). It reads the language
/// at the moment it is called, so never keep its result in a constant or a static: build such text in a function.
pub fn t(key: &str) -> String {
    LANGUAGE_STORE.get_state().t.t(key)
}

/// [`t`] with values for the text's placeholders: `t('namespace.key', { name, count })`.
pub fn tv(key: &str, vars: TranslateVars) -> String {
    LANGUAGE_STORE.get_state().t.tv(key, vars)
}
