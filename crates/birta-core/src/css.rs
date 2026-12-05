//! The stylesheets that give rendered documents birta's look.
//!
//! Include them in this order, then the active theme's
//! [`VariantData::css_vars`](crate::theme::VariantData::css_vars), which
//! overrides the colours at equal specificity.

/// GitHub's markdown stylesheet. Styles everything inside `.markdown-body`.
pub const GITHUB_MARKDOWN: &str = include_str!("../assets/github-markdown.css");

/// `[data-theme="light"|"dark"]` selectors, so a light/dark toggle works
/// regardless of the OS colour scheme.
pub const THEME_OVERRIDES: &str = include_str!("../assets/theme-overrides.css");

/// Page-level styles: the `--birta-*` colour variables, the body background,
/// the highlighted-source view from
/// [`render_source`](crate::render::render_source), and the chrome of birta's
/// own viewer (header, theme controls, reading mode).
pub const PAGE: &str = include_str!("../assets/page.css");

/// Class-based code highlighting colours, used when rendering without a
/// [`SyntaxTheme`](crate::theme::SyntaxTheme).
pub const SYNTAX: &str = include_str!("../assets/syntax.css");

/// Colours for GitHub-style alerts (`> [!NOTE]`), driven by the `--alert-*`
/// variables. Applies when the root element has a `data-birta-theme` attribute.
pub const ALERTS: &str = include_str!("../assets/alerts.css");

/// Styles for [`diff`](crate::diff::diff) output, unified or side by side.
///
/// Include it after [`ALERTS`], plus [`SYNTAX`] when diffing without a
/// [`SyntaxTheme`](crate::theme::SyntaxTheme). Its colours come from the theme's
/// syntax diff scopes when the theme's CSS variables carry them, else from the
/// alert colours. In class mode the syntax classes inside a diff are unscoped:
/// a host that scopes its syntax CSS (e.g. to `pre.syntax-highlighting`) must
/// also scope it to `.birta-diff`.
pub const DIFF: &str = include_str!("../assets/diff.css");

#[cfg(test)]
mod tests {
    #[test]
    fn diff_colours_fall_back_from_syntax_theme_to_alerts() {
        assert!(super::DIFF.contains("var(--birta-diff-add, var(--alert-tip"));
        assert!(super::DIFF.contains("var(--birta-diff-del, var(--alert-caution"));
    }

    #[test]
    fn diff_uses_github_primer_colours_for_github() {
        // Primer diffBlob tokens: addition/deletion line, number and word backgrounds
        for token in [
            "#dafbe1", "#aceebb", "#ffebe9", "#ffcecb", "#ddf4ff", "#b6e3ff",
        ] {
            assert!(super::DIFF.contains(token), "light {token}");
        }
        for token in [
            "#2ea04326",
            "#3fb9504d",
            "#2ea04366",
            "#f851491a",
            "#f851494d",
            "#f8514966",
        ] {
            assert!(super::DIFF.contains(token), "dark {token}");
        }
        // Tokens sit on the data-theme element itself, so the nearest one decides the mode,
        // and the diff paints text and background from the same tokens as its rows
        assert!(super::DIFF.contains("[data-theme=\"light\"] {\n  --birta-diff-fg: #1f2328;"));
        assert!(super::DIFF.contains("[data-theme=\"dark\"] {\n  --birta-diff-fg: #f0f6fc;"));
        assert!(!super::DIFF.contains("[data-theme=\"light\"] .birta-diff"));
        assert!(
            super::DIFF
                .contains("color: var(--birta-diff-fg);\n  background: var(--birta-diff-bg);")
        );
        // Derived colours apply to every birta theme except github itself
        assert!(
            super::DIFF
                .contains("[data-birta-theme]:not([data-birta-theme=\"github\"]) .birta-diff {")
        );
    }

    #[test]
    fn diff_css_resets_syntax_spans_and_scopes_the_container() {
        assert!(super::DIFF.contains(".birta-diff .diff-text span {"));
        assert!(super::DIFF.contains(
            ".birta-diff[data-layout=\"auto\"] {\n  container: birta-diff / inline-size;"
        ));
        // Forced layouts must not become size containers, which collapse in shrink-to-fit parents
        assert_eq!(super::DIFF.matches("container: birta-diff").count(), 1);
    }

    #[test]
    fn syntax_colours_follow_the_nearest_data_theme() {
        assert!(super::SYNTAX.contains("[data-theme=\"light\"] {\n  --birta-syn-bg: #f6f8fa;"));
        assert!(super::SYNTAX.contains("[data-theme=\"dark\"] {\n  --birta-syn-bg: #161b22;"));
        // No rule may key a token colour on an ancestor's mode
        assert!(!super::SYNTAX.contains("[data-theme=\"dark\"] ."));
        assert!(!super::SYNTAX.contains(":root:not([data-theme"));
    }

    #[test]
    fn markdown_source_colours_apply_to_the_github_theme_only() {
        let guard = ":is(:root:not([data-birta-theme]), [data-birta-theme=\"github\"])";
        for scope in [
            ".markup.heading.markdown",
            ".markup.raw.inline.markdown",
            ".punctuation.definition.raw.markdown",
            ".punctuation.definition.bold.markdown",
            ".punctuation.definition.list_item.markdown",
            ".constant.other.language-name.markdown",
            ".markup.underline.link.markdown",
            ".punctuation.definition.link.markdown",
            ".punctuation.definition.image.markdown",
            ".punctuation.definition.metadata.markdown",
            ".punctuation.separator.table-cell.markdown",
        ] {
            assert!(
                super::SYNTAX.contains(&format!("{guard} {scope}")),
                "{scope}"
            );
        }
        for (token, light, dark) in [
            ("md-heading", "#0550ae", "#1f6feb"),
            ("md-string", "#0a3069", "#a5d6ff"),
            ("md-code", "#0550ae", "#79c0ff"),
            ("md-bullet", "#953800", "#ffa657"),
            ("md-lang", "#6639ba", "#d2a8ff"),
            ("md-table", "#3b2300", "#f2cc60"),
        ] {
            assert!(
                super::SYNTAX.contains(&format!("--birta-syn-{token}: {light};")),
                "{token}"
            );
            assert!(
                super::SYNTAX.contains(&format!("--birta-syn-{token}: {dark};")),
                "{token}"
            );
        }
    }

    /// Every word a bundled grammar's scopes can put in a token span's class list.
    fn scope_atoms() -> std::collections::HashSet<String> {
        use syntect::parsing::syntax_definition::Pattern;
        let builder = crate::highlight::syntax_set().clone().into_builder();
        let mut atoms = std::collections::HashSet::new();
        for syntax in builder.syntaxes() {
            let mut scopes = vec![syntax.scope];
            for context in syntax.contexts.values() {
                scopes.extend(&context.meta_scope);
                scopes.extend(&context.meta_content_scope);
                for pattern in &context.patterns {
                    if let Pattern::Match(m) = pattern {
                        scopes.extend(&m.scope);
                        for (_, captured) in m.captures.iter().flatten() {
                            scopes.extend(captured);
                        }
                    }
                }
            }
            for scope in scopes {
                atoms.extend(scope.build_string().split('.').map(str::to_owned));
            }
        }
        atoms
    }

    /// Classes in `css` selectors written bare (`.tag`), not pinned to an
    /// element as in `a.tag` or `:where(a).tag`.
    fn bare_selector_classes(css: &str) -> Vec<String> {
        let mut without_comments = String::new();
        let mut rest = css;
        while let Some(start) = rest.find("/*") {
            without_comments.push_str(&rest[..start]);
            rest = rest[start..]
                .find("*/")
                .map_or("", |end| &rest[start + end + 2..]);
        }
        without_comments.push_str(rest);
        let mut classes = Vec::new();
        // A selector is the text before each `{`, back to the previous brace
        for block in without_comments.split('{') {
            let selector = block.rsplit(['}', ';']).next().unwrap_or("");
            let bytes = selector.as_bytes();
            for (i, _) in selector.match_indices('.') {
                let pinned = i > 0
                    && (bytes[i - 1].is_ascii_alphanumeric()
                        || matches!(bytes[i - 1], b'-' | b'_' | b')'));
                let name: String = selector[i + 1..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                    .collect();
                if !pinned && name.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    classes.push(name);
                }
            }
        }
        classes
    }

    #[test]
    fn chrome_rules_cannot_match_syntax_token_spans() {
        let atoms = scope_atoms();
        assert!(atoms.contains("tag") && atoms.contains("anchor"));
        for (name, css) in [
            ("page.css", super::PAGE),
            ("alerts.css", super::ALERTS),
            ("diff.css", super::DIFF),
            ("theme-overrides.css", super::THEME_OVERRIDES),
        ] {
            let clashes: Vec<_> = bare_selector_classes(css)
                .into_iter()
                .filter(|class| atoms.contains(class))
                .collect();
            assert!(
                clashes.is_empty(),
                "{name}: pin {clashes:?} to their element"
            );
        }
        // The vendored sheet stays as GitHub ships it; page.css undoes its clashes
        let mut vendored: Vec<_> = bare_selector_classes(super::GITHUB_MARKDOWN)
            .into_iter()
            .filter(|class| atoms.contains(class))
            .collect();
        vendored.sort();
        vendored.dedup();
        assert_eq!(vendored, ["anchor"], "reset new clashes in page.css");
        assert!(super::PAGE.contains(".markdown-body :not(a).anchor {"));
    }

    #[test]
    fn page_header_bar_cannot_match_syntax_scope_spans() {
        // Syntect emits `<span class="... header ...">` for table header lines
        for line in super::PAGE.lines() {
            let selector = line.trim_start();
            assert!(!selector.starts_with(".header {"), "{line}");
            assert!(!selector.starts_with(".header."), "{line}");
            assert!(!selector.contains(" .header {"), "{line}");
        }
        assert!(super::PAGE.contains("header.header {"));
    }

    #[test]
    fn page_defaults_never_outrank_theme_variables() {
        assert!(!super::SYNTAX.contains(".punctuation.section.table-header.markdown"));
        // Theme vars are `:root, .markdown-body, [data-theme=…]` at (0,1,0); page defaults must be lower
        assert!(super::PAGE.contains(":where(:root) {"));
        assert!(super::PAGE.contains(":where(:root:not([data-theme=\"light\"])) {"));
        assert!(!super::PAGE.contains("\n:root {"));
    }
}
