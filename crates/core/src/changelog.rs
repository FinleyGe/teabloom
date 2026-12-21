use crate::markdown::{MarkdownInline, parse_markdown_inlines};

/// Compile-time embedded `CHANGELOG.md` from the repository root.
pub const EMBEDDED_CHANGELOG: &str = include_str!("../../../CHANGELOG.md");

/// Public GitHub Releases page for Teabloom.
pub const GITHUB_RELEASES_URL: &str = "https://github.com/FinleyGe/teabloom/releases";

/// Keep a Changelog section category.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangelogCategory {
    Added,
    Changed,
    Fixed,
    Deprecated,
    Removed,
    Security,
    Other,
}

impl ChangelogCategory {
    fn from_heading(heading: &str) -> Self {
        match heading.trim().to_ascii_lowercase().as_str() {
            "added" => Self::Added,
            "changed" => Self::Changed,
            "fixed" => Self::Fixed,
            "deprecated" => Self::Deprecated,
            "removed" => Self::Removed,
            "security" => Self::Security,
            _ => Self::Other,
        }
    }
}

/// A categorized group of bullet entries inside a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangelogSection {
    pub category: ChangelogCategory,
    pub heading: String,
    pub items: Vec<Vec<MarkdownInline>>,
}

/// A single version entry parsed from `CHANGELOG.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangelogRelease {
    pub version: String,
    pub date: Option<String>,
    pub is_unreleased: bool,
    pub sections: Vec<ChangelogSection>,
}

/// Parse the compile-time embedded `CHANGELOG.md`.
pub fn embedded_changelog_releases() -> Vec<ChangelogRelease> {
    parse_changelog(EMBEDDED_CHANGELOG)
}

/// Parse a Keep a Changelog Markdown document into structured releases.
///
/// Recognizes `## [Version] - YYYY-MM-DD` (or `## [Unreleased]`), `### Category`,
/// and `- ` / `* ` bullet items (with indented continuation lines). Each bullet
/// is parsed into inline spans (`**bold**`, `*italic*`, `` `code` ``) using
/// `parse_markdown_inlines`.
pub fn parse_changelog(markdown: &str) -> Vec<ChangelogRelease> {
    let mut releases: Vec<ChangelogRelease> = Vec::new();
    let mut current_release: Option<ChangelogRelease> = None;
    let mut current_section: Option<ChangelogSection> = None;
    let mut current_item: Option<String> = None;

    let flush_item = |item: &mut Option<String>, section: &mut Option<ChangelogSection>| {
        if let Some(raw) = item.take() {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && let Some(sec) = section.as_mut()
            {
                sec.items.push(parse_markdown_inlines(trimmed));
            }
        }
    };

    let flush_section = |item: &mut Option<String>,
                         section: &mut Option<ChangelogSection>,
                         release: &mut Option<ChangelogRelease>| {
        flush_item(item, section);
        if let Some(sec) = section.take()
            && !sec.items.is_empty()
            && let Some(rel) = release.as_mut()
        {
            rel.sections.push(sec);
        }
    };

    let flush_release = |item: &mut Option<String>,
                         section: &mut Option<ChangelogSection>,
                         release: &mut Option<ChangelogRelease>,
                         out: &mut Vec<ChangelogRelease>| {
        flush_section(item, section, release);
        if let Some(rel) = release.take()
            && !rel.sections.is_empty()
        {
            out.push(rel);
        }
    };

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim();

        // Skip link reference definitions such as `[unreleased]: https://...`.
        if trimmed.starts_with('[') && trimmed.contains("]:") {
            flush_item(&mut current_item, &mut current_section);
            continue;
        }

        // Release heading: `## [0.1.0] - 2026-12-07` or `## [Unreleased]`
        if let Some(rest) = trimmed.strip_prefix("## ") {
            flush_release(
                &mut current_item,
                &mut current_section,
                &mut current_release,
                &mut releases,
            );
            let (version, date) = parse_release_heading(rest);
            if !version.is_empty() {
                let is_unreleased = version.eq_ignore_ascii_case("unreleased");
                current_release = Some(ChangelogRelease {
                    version,
                    date,
                    is_unreleased,
                    sections: Vec::new(),
                });
            }
            continue;
        }

        // Category heading: `### Added`
        if let Some(rest) = trimmed.strip_prefix("### ") {
            if current_release.is_some() {
                flush_section(&mut current_item, &mut current_section, &mut current_release);
                let heading = rest.trim().to_string();
                if !heading.is_empty() {
                    current_section = Some(ChangelogSection {
                        category: ChangelogCategory::from_heading(&heading),
                        heading,
                        items: Vec::new(),
                    });
                }
            }
            continue;
        }

        // Bullet item: `- ...` or `* ...`
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            if current_release.is_some() {
                // If a release has bullets without an explicit `###` heading, group under Other.
                if current_section.is_none() {
                    current_section = Some(ChangelogSection {
                        category: ChangelogCategory::Other,
                        heading: String::new(),
                        items: Vec::new(),
                    });
                }
                flush_item(&mut current_item, &mut current_section);
                current_item = Some(rest.trim().to_string());
            }
            continue;
        }

        // Blank line terminates any in-progress bullet continuation.
        if trimmed.is_empty() {
            flush_item(&mut current_item, &mut current_section);
            continue;
        }

        // Indented continuation line belonging to the current bullet item.
        if (raw_line.starts_with(' ') || raw_line.starts_with('\t'))
            && let Some(item_buf) = current_item.as_mut()
        {
            item_buf.push(' ');
            item_buf.push_str(trimmed);
        }
    }

    flush_release(
        &mut current_item,
        &mut current_section,
        &mut current_release,
        &mut releases,
    );

    releases
}

fn parse_release_heading(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if let Some(after_open) = trimmed.strip_prefix('[')
        && let Some(close_idx) = after_open.find(']')
    {
        let version = after_open[..close_idx].trim().to_string();
        let tail = after_open[close_idx + 1..].trim();
        let date = tail
            .strip_prefix('-')
            .or_else(|| tail.strip_prefix('—'))
            .or_else(|| tail.strip_prefix('–'))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        return (version, date);
    }

    if let Some((left, right)) = trimmed.split_once(" - ") {
        let version = left.trim().trim_start_matches('v').to_string();
        let date = Some(right.trim().to_string()).filter(|s| !s.is_empty());
        return (version, date);
    }

    (trimmed.to_string(), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_changelog_parses_non_empty_releases() {
        assert!(!EMBEDDED_CHANGELOG.trim().is_empty());
        let releases = embedded_changelog_releases();
        assert!(
            releases.len() >= 2,
            "expected at least [0.2.0] and [0.1.0], got {}",
            releases.len()
        );

        let v020 = releases
            .iter()
            .find(|r| r.version == "0.2.0")
            .expect("CHANGELOG.md should contain [0.2.0]");
        assert!(!v020.is_unreleased);
        assert_eq!(v020.date.as_deref(), Some("2026-12-21"));
        assert!(
            v020.sections.iter().any(|s| s.category == ChangelogCategory::Added),
            "[0.2.0] should contain an Added section"
        );
        assert!(
            v020.sections.iter().any(|s| s.category == ChangelogCategory::Changed),
            "[0.2.0] should contain a Changed section"
        );
        assert!(
            v020.sections.iter().any(|s| s.category == ChangelogCategory::Fixed),
            "[0.2.0] should contain a Fixed section"
        );

        let v010 = releases
            .iter()
            .find(|r| r.version == "0.1.0")
            .expect("CHANGELOG.md should contain [0.1.0]");
        assert_eq!(v010.date.as_deref(), Some("2026-12-07"));
        assert!(!v010.sections.is_empty());

        for release in &releases {
            assert!(!release.version.is_empty());
            assert!(
                !release.sections.is_empty(),
                "release {} should not be empty",
                release.version
            );
            for section in &release.sections {
                assert!(
                    !section.items.is_empty(),
                    "section {} in {} should have items",
                    section.heading,
                    release.version
                );
                for item in &section.items {
                    assert!(!item.is_empty());
                    for span in item {
                        if let MarkdownInline::Text(text) = span {
                            assert!(
                                !text.contains("**"),
                                "unparsed bold marker in release {}: {}",
                                release.version,
                                text
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn parse_changelog_skips_empty_unreleased_placeholder() {
        let md = r#"
# Changelog

## [Unreleased]

## [0.2.0] - 2026-12-21

### Added
- Official 0.2.0 release.
"#;
        let releases = parse_changelog(md);
        assert_eq!(releases.len(), 1);
        assert!(!releases[0].is_unreleased);
        assert_eq!(releases[0].version, "0.2.0");
        assert_eq!(releases[0].date.as_deref(), Some("2026-12-21"));
    }

    #[test]
    fn parse_changelog_handles_categories_inlines_and_continuations() {
        let md = r#"
# Changelog

Intro paragraph ignored.

## [Unreleased]

### Added
- **Feature A**: supports `Cmd/Ctrl+K` and *italic* emphasis.
  Continuation line stays attached.

### Changed
- Updated layout defaults.

### Fixed
- Fixed crash on empty input.

## [0.1.0] - 2026-12-07

### Added
* Initial release.

[unreleased]: https://github.com/FinleyGe/teabloom/compare/v0.1.0...HEAD
"#;
        let releases = parse_changelog(md);
        assert_eq!(releases.len(), 2);

        assert!(releases[0].is_unreleased);
        assert_eq!(releases[0].version, "Unreleased");
        assert_eq!(releases[0].date, None);
        assert_eq!(releases[0].sections.len(), 3);
        assert_eq!(releases[0].sections[0].category, ChangelogCategory::Added);
        assert_eq!(releases[0].sections[1].category, ChangelogCategory::Changed);
        assert_eq!(releases[0].sections[2].category, ChangelogCategory::Fixed);

        let first_item = &releases[0].sections[0].items[0];
        assert!(first_item.contains(&MarkdownInline::Bold("Feature A".to_string())));
        assert!(first_item.contains(&MarkdownInline::Code("Cmd/Ctrl+K".to_string())));
        assert!(first_item.contains(&MarkdownInline::Italic("italic".to_string())));
        assert!(first_item.iter().any(|s| match s {
            MarkdownInline::Text(t) => t.contains("Continuation line stays attached."),
            _ => false,
        }));

        assert!(!releases[1].is_unreleased);
        assert_eq!(releases[1].version, "0.1.0");
        assert_eq!(releases[1].date.as_deref(), Some("2026-12-07"));
        assert_eq!(releases[1].sections.len(), 1);
        assert_eq!(releases[1].sections[0].items.len(), 1);
    }

    #[test]
    fn parse_changelog_handles_empty_and_malformed_input() {
        assert!(parse_changelog("").is_empty());
        assert!(parse_changelog("# Just a title\nSome text").is_empty());

        let md = "## 0.2.0 - 2027-01-01\n- Loose bullet without category\n### Custom\n- Custom item\n";
        let releases = parse_changelog(md);
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].version, "0.2.0");
        assert_eq!(releases[0].date.as_deref(), Some("2027-01-01"));
        assert_eq!(releases[0].sections.len(), 2);
        assert_eq!(releases[0].sections[0].category, ChangelogCategory::Other);
        assert_eq!(releases[0].sections[1].heading, "Custom");
    }

    #[test]
    fn github_releases_url_is_safe() {
        assert!(crate::is_safe_url(GITHUB_RELEASES_URL));
    }
}
