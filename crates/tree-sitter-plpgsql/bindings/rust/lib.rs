use tree_sitter_language::LanguageFn;

unsafe extern "C" {
    fn tree_sitter_plpgsql() -> *const ();
}

/// Parser for tolerant highlighting of an isolated PL/pgSQL body.
pub const LANGUAGE: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_plpgsql) };
pub const HIGHLIGHTS_QUERY: &str = include_str!("../../queries/highlights.scm");
