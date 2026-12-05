//! Opt-in Rust module mapping built on the existing workspace search and read boundaries.

mod lexical;

use super::context::{
    is_oversized_error, read_workspace, repository_search_error, revision_of,
    RepositoryContextError,
};
use crate::task_lifecycle::{TaskSession, WorkspaceSearchLocation};
use crate::tools::AdvisorySearchOmissions;
use lexical::{outer_attribute_prefix, top_level_module_lines};
use serde::Serialize;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;

const MAX_REPOSITORY_MAP_FILES: usize = 64;
const MAX_REPOSITORY_MAP_SOURCE_BYTES: usize = 2 * 1024 * 1024;
const MAX_REPOSITORY_MAP_ENTRIES: usize = 128;
const MAX_REPOSITORY_MAP_CONTEXT_BYTES: usize = 4 * 1024;
const MIN_GOAL_TERM_BYTES: usize = 3;
const QUERY: &str = "mod ";
const RUST_RESERVED_KEYWORDS: [&str; 49] = [
    "abstract", "as", "become", "box", "break", "const", "continue", "crate", "do", "else", "enum",
    "extern", "false", "final", "fn", "for", "if", "impl", "in", "let", "loop", "macro", "match",
    "mod", "move", "mut", "override", "priv", "pub", "ref", "return", "Self", "self", "static",
    "struct", "super", "trait", "true", "try", "type", "typeof", "union", "unsafe", "unsized",
    "use", "virtual", "where", "while", "yield",
];

/// A bounded, opt-in index of out-of-line Rust module declarations.
///
/// File candidates use Rust's conventional module layout and are advisory; callers must still
/// verify a candidate through the existing workspace read operation. This map does not parse
/// Rust symbols or grant workspace access.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct RepositoryModuleMap {
    pub modules: Vec<RepositoryModuleEntry>,
    pub files_examined: usize,
    /// Total bytes returned by safe reads, including a final file discarded at the source cap.
    pub source_bytes_read: usize,
    /// Stale or unusable sources, including invalid UTF-8 omitted by advisory search.
    pub stale_skipped: usize,
    pub oversized_skipped: usize,
    /// Serialized module entries, capped at 4 KiB.
    pub bytes: usize,
    pub truncated: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct RepositoryModuleEntry {
    pub name: String,
    pub declared_in: String,
    pub line: usize,
    /// SHA-256 prefix of the source file containing the declaration.
    pub revision: String,
    /// Conventional Rust paths only; no candidates are emitted when an override may apply.
    pub conventional_path_candidates: Option<Vec<String>>,
}

/// Collects an opt-in Rust module map through the existing bounded workspace search and read
/// operations. The normal planner continues to use the existing bounded-search context.
pub fn collect_repository_module_map(
    session: &TaskSession,
    task_id: Uuid,
    turn_id: Uuid,
    goal: &str,
) -> Result<RepositoryModuleMap, RepositoryContextError> {
    collect_repository_module_map_with_advisory_sources(
        goal,
        |query| {
            session
                .search_advisory_workspace_locations(task_id, turn_id, query)
                .map_err(repository_search_error)
        },
        |path| read_workspace(session, task_id, turn_id, path),
    )
}

#[cfg(test)]
fn collect_repository_module_map_with_sources<F, G>(
    goal: &str,
    mut search: F,
    read: G,
) -> Result<RepositoryModuleMap, RepositoryContextError>
where
    F: FnMut(&str) -> Result<Vec<WorkspaceSearchLocation>, RepositoryContextError>,
    G: FnMut(&Path) -> Result<String, RepositoryContextError>,
{
    collect_repository_module_map_with_advisory_sources(
        goal,
        |query| search(query).map(|locations| (locations, AdvisorySearchOmissions::default())),
        read,
    )
}

fn collect_repository_module_map_with_advisory_sources<F, G>(
    goal: &str,
    mut search: F,
    mut read: G,
) -> Result<RepositoryModuleMap, RepositoryContextError>
where
    F: FnMut(
        &str,
    ) -> Result<
        (Vec<WorkspaceSearchLocation>, AdvisorySearchOmissions),
        RepositoryContextError,
    >,
    G: FnMut(&Path) -> Result<String, RepositoryContextError>,
{
    let mut map = RepositoryModuleMap::default();
    let locations = match search(QUERY) {
        Ok((locations, omissions)) => {
            map.oversized_skipped = omissions.oversized;
            map.stale_skipped = omissions.non_utf8;
            map.truncated = omissions.oversized != 0 || omissions.non_utf8 != 0;
            locations
        }
        Err(RepositoryContextError::TaskUnavailable) => {
            return Err(RepositoryContextError::TaskUnavailable);
        }
        Err(RepositoryContextError::SearchFailed(message)) if is_oversized_error(&message) => {
            map.oversized_skipped = 1;
            map.truncated = true;
            // Even without entries, the serialized module array is [].
            map.bytes = b"[]".len();
            return Ok(map);
        }
        Err(error) => return Err(error),
    };

    let mut locations_by_path = BTreeMap::<PathBuf, (String, Vec<usize>)>::new();
    for location in locations {
        if location.path.is_absolute()
            || location.path.components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
            || location
                .path
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("rs")
        {
            map.stale_skipped += 1;
            continue;
        }
        match locations_by_path.entry(location.path) {
            Entry::Vacant(entry) => {
                let Some(display_path) = entry.key().to_str().map(str::to_owned) else {
                    map.stale_skipped += 1;
                    continue;
                };
                entry.insert((display_path, vec![location.line]));
            }
            Entry::Occupied(mut entry) => entry.get_mut().1.push(location.line),
        }
    }
    // Preserve native order unless the file cap would omit some sources.
    // Above the cap, try conventional root names first, then shallower other
    // paths that may declare child modules. Keep native order among ties.
    let mut sources: Vec<_> = locations_by_path.into_iter().collect();
    if sources.len() > MAX_REPOSITORY_MAP_FILES {
        map.truncated = true;
        sources.sort_by_cached_key(|(path, _)| {
            if matches!(
                path.file_name().and_then(|name| name.to_str()),
                Some("lib.rs" | "main.rs")
            ) {
                (false, 0)
            } else {
                (true, path.components().count())
            }
        });
    }
    let mut source_bytes = 0_usize;
    let mut entries = Vec::new();
    for (path, (display_path, matched_lines)) in sources.into_iter().take(MAX_REPOSITORY_MAP_FILES)
    {
        map.files_examined += 1;
        let contents = match read(&path) {
            Ok(contents) => contents,
            Err(RepositoryContextError::TaskUnavailable) => {
                return Err(RepositoryContextError::TaskUnavailable);
            }
            Err(RepositoryContextError::SearchFailed(message)) if is_oversized_error(&message) => {
                map.oversized_skipped += 1;
                map.truncated = true;
                continue;
            }
            Err(_) => {
                map.stale_skipped += 1;
                continue;
            }
        };
        let bytes_after_read = source_bytes.saturating_add(contents.len());
        map.source_bytes_read = bytes_after_read;
        if bytes_after_read > MAX_REPOSITORY_MAP_SOURCE_BYTES {
            map.truncated = true;
            break;
        }
        source_bytes = bytes_after_read;

        let lines = top_level_module_lines(&contents);
        let current_matches = matched_lines
            .into_iter()
            .filter(|line| {
                line.checked_sub(1)
                    .and_then(|index| lines.get(index))
                    .is_some_and(|contents| contents.contains(QUERY))
            })
            .collect::<BTreeSet<_>>();
        if current_matches.is_empty() {
            map.stale_skipped += 1;
            continue;
        }

        let revision = revision_of(&contents);
        let mut custom_path_attribute = false;
        let mut attribute_depth = 0_usize;
        let mut attribute = String::new();
        for (index, line) in lines.iter().enumerate() {
            let line_number = index + 1;
            let mut rest = line.trim_start();
            if rest.is_empty() || rest.starts_with("//") {
                continue;
            }
            while !rest.is_empty() && (attribute_depth > 0 || rest.starts_with("#[")) {
                let (end, remaining) = outer_attribute_prefix(rest, attribute_depth);
                attribute.push_str(&rest[..end]);
                attribute.push(' ');
                attribute_depth = remaining;
                if attribute_depth == 0 {
                    custom_path_attribute |= attribute_may_override_module_path(&attribute);
                    attribute.clear();
                }
                rest = rest[end..].trim_start();
            }
            if rest.is_empty() {
                continue;
            }
            if let Some(name) = parse_module_declaration(rest) {
                if current_matches.contains(&line_number) {
                    entries.push(RepositoryModuleEntry {
                        name: name.clone(),
                        declared_in: display_path.clone(),
                        line: line_number,
                        revision: revision.clone(),
                        conventional_path_candidates: if custom_path_attribute {
                            None
                        } else {
                            Some(conventional_module_paths(&path, &name))
                        },
                    });
                }
                custom_path_attribute = false;
                continue;
            }
            custom_path_attribute = false;
        }
    }

    let goal_terms = goal_terms(goal);
    entries.sort_by_key(|entry| {
        (
            !goal_terms.contains(&entry.name.to_ascii_lowercase()),
            entry.declared_in.clone(),
            entry.line,
            entry.name.clone(),
        )
    });
    entries
        .dedup_by(|left, right| left.declared_in == right.declared_in && left.line == right.line);
    if entries.len() > MAX_REPOSITORY_MAP_ENTRIES {
        map.truncated = true;
        entries.truncate(MAX_REPOSITORY_MAP_ENTRIES);
    }

    for entry in entries {
        map.modules.push(entry);
        let bytes = serde_json::to_vec(&map.modules).map_or(usize::MAX, |encoded| encoded.len());
        if bytes > MAX_REPOSITORY_MAP_CONTEXT_BYTES {
            map.modules.pop();
            map.truncated = true;
            break;
        }
    }
    map.bytes = serde_json::to_vec(&map.modules).map_or(0, |encoded| encoded.len());
    Ok(map)
}

fn goal_terms(goal: &str) -> BTreeSet<String> {
    goal.split(|character: char| {
        !(character.is_ascii_alphanumeric() || matches!(character, '_' | ':' | '-'))
    })
    .map(|term| term.trim_matches(|character| matches!(character, ':' | '-')))
    .filter(|term| term.len() >= MIN_GOAL_TERM_BYTES)
    .map(str::to_owned)
    .map(|term| term.to_ascii_lowercase())
    .collect()
}

fn parse_module_declaration(line: &str) -> Option<String> {
    let mut declaration = line.trim();
    declaration = declaration
        .split_once("//")
        .map_or(declaration, |(head, _)| head)
        .trim();
    if let Some(rest) = declaration
        .strip_prefix("pub")
        .filter(|rest| rest.starts_with([' ', '\t', '(']))
    {
        let rest = rest.trim_start_matches([' ', '\t']);
        declaration = if let Some(rest) = rest.strip_prefix('(') {
            let (scope, after_scope) = rest.split_once(')')?;
            let scope = scope.trim();
            // Recognize the scope shape, without resolving paths or editions.
            let explicit_path = scope.strip_prefix("in").is_some_and(|path| {
                (path.starts_with(char::is_whitespace) || path.starts_with("::"))
                    && !path.trim().is_empty()
            });
            if !matches!(scope, "crate" | "self" | "super") && !explicit_path {
                return None;
            }
            after_scope.trim_start()
        } else {
            rest
        };
    }
    let (name, trailing) = declaration.strip_prefix("mod ")?.split_once(';')?;
    if !trailing.trim().is_empty() {
        return None;
    }
    let name = name.trim();
    let raw_identifier = name.strip_prefix("r#");
    let identifier = raw_identifier.unwrap_or(name);
    if matches!(identifier, "_" | "crate" | "self" | "Self" | "super")
        || (raw_identifier.is_none() && RUST_RESERVED_KEYWORDS.contains(&identifier))
    {
        return None;
    }
    let mut characters = identifier.chars();
    let first = characters.next()?;
    if !(first == '_' || first.is_ascii_alphabetic())
        || !characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(identifier.to_owned())
}

// Examine masked attribute tokens only; never parse a path string or evaluate a cfg.
fn attribute_may_override_module_path(attribute: &str) -> bool {
    let identifier = |c: char| c.is_alphanumeric() || c == '_';
    let attribute = attribute
        .strip_prefix("#[")
        .unwrap_or_default()
        .trim_start();
    let kind = attribute.split(|c: char| !identifier(c)).next();
    match kind {
        Some("path") => true,
        Some("cfg_attr") => attribute.match_indices("path").any(|(offset, name)| {
            !attribute[..offset]
                .chars()
                .next_back()
                .is_some_and(identifier)
                && attribute[offset + name.len()..]
                    .trim_start()
                    .starts_with('=')
        }),
        _ => false,
    }
}

fn conventional_module_paths(declared_in: &Path, name: &str) -> Vec<String> {
    let parent = declared_in.parent().unwrap_or_else(|| Path::new("."));
    let file_name = declared_in.file_name().and_then(|name| name.to_str());
    let base = if matches!(file_name, Some("lib.rs" | "main.rs" | "mod.rs")) {
        parent.to_path_buf()
    } else {
        parent.join(declared_in.file_stem().unwrap_or_default())
    };
    [
        base.join(format!("{name}.rs")),
        base.join(name).join("mod.rs"),
    ]
    .into_iter()
    .filter_map(|path| path.into_os_string().into_string().ok())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_lifecycle::WorkspaceSearchLocation;

    #[test]
    fn module_map_uses_attributed_declarations_and_goal_order() {
        let contents = concat!(
            "// mod comment_only;\n",
            "#[path = \"custom.rs\"]\n",
            "mod custom;\n",
            "pub mod api;\n",
            "pub(crate) mod parser; // module comment\n",
            "pub mod type;\n",
            "mod inline { fn ignored() {} }\n",
        );
        let locations = search_locations("src/lib.rs", contents);

        let map = collect_repository_module_map_with_sources(
            "Fix parser behavior",
            |query| {
                assert_eq!(query, QUERY);
                Ok(locations.clone())
            },
            |path| {
                assert_eq!(path, Path::new("src/lib.rs"));
                Ok(contents.to_owned())
            },
        )
        .expect("collect bounded module map");

        assert_eq!(map.files_examined, 1);
        assert_eq!(map.modules.len(), 3);
        assert_eq!(map.modules[0].name, "parser");
        assert_eq!(map.modules[0].declared_in, "src/lib.rs");
        assert_eq!(map.modules[0].line, 5);
        assert_eq!(map.modules[0].revision.len(), 12);
        assert_eq!(
            map.modules[0]
                .conventional_path_candidates
                .as_ref()
                .expect("conventional module paths"),
            &["src/parser.rs".to_owned(), "src/parser/mod.rs".to_owned()]
        );
        assert_eq!(map.modules[1].name, "custom");
        assert_eq!(map.modules[1].conventional_path_candidates, None);
        assert!(!map.modules.iter().any(|entry| entry.name == "inline"));
        assert!(!map.modules.iter().any(|entry| entry.name == "comment_only"));
        assert!(map.bytes <= MAX_REPOSITORY_MAP_CONTEXT_BYTES);
        assert!(!map.truncated);
    }

    #[test]
    fn module_map_accepts_horizontal_spacing_after_public_visibility() {
        let contents = concat!(
            "pub\tmod parser;\n",
            "pub   mod lexer;\n",
            "pub(crate)\tmod scoped;\n",
            "pub \t(crate) mod spaced;\n",
            "pub (in crate) mod local;\n",
            "public mod not_a_visibility_keyword;\n",
        );
        let locations = search_locations("src/lib.rs", contents);
        let map = collect_repository_module_map_with_sources(
            "Find parser",
            |_| Ok(locations.clone()),
            |_| Ok(contents.to_owned()),
        )
        .unwrap();

        assert_eq!(
            map.modules
                .iter()
                .map(|entry| (entry.name.as_str(), entry.line))
                .collect::<Vec<_>>(),
            [
                ("parser", 1),
                ("lexer", 2),
                ("scoped", 3),
                ("spaced", 4),
                ("local", 5)
            ]
        );
        assert!(!map.truncated);
    }

    #[test]
    fn module_map_omits_unrecognized_scoped_visibility() {
        let contents = concat!(
            "pub(self) mod local;\n",
            "pub(super) mod parent;\n",
            "pub(in crate::outer) mod restricted;\n",
            "pub(in::outer) mod legacy;\n",
            "pub() mod empty_scope;\n",
            "pub(other) mod unknown_scope;\n",
            "pub(in) mod missing_path;\n",
            "pub(inside) mod partial_keyword;\n",
        );
        let locations = search_locations("src/outer/nested.rs", contents);
        let map = collect_repository_module_map_with_sources(
            "Find nested modules",
            |_| Ok(locations.clone()),
            |_| Ok(contents.to_owned()),
        )
        .unwrap();

        assert_eq!(
            map.modules
                .iter()
                .map(|entry| (entry.name.as_str(), entry.line))
                .collect::<Vec<_>>(),
            [
                ("local", 1),
                ("parent", 2),
                ("restricted", 3),
                ("legacy", 4)
            ]
        );
        assert!(!map.truncated);
    }

    #[test]
    fn module_map_keeps_valid_raw_keywords_without_inventing_reserved_paths() {
        let contents = concat!(
            "mod r#type;\n",
            "mod r#crate;\n",
            "mod r#self;\n",
            "mod r#Self;\n",
            "mod r#super;\n",
            "mod r#_;\n",
            "mod _;\n",
        );
        let locations = search_locations("src/lib.rs", contents);
        let map = collect_repository_module_map_with_sources(
            "Find the type module",
            |_| Ok(locations.clone()),
            |_| Ok(contents.to_owned()),
        )
        .unwrap();

        assert_eq!(map.modules.len(), 1);
        let entry = &map.modules[0];
        assert_eq!(entry.name, "type");
        assert_eq!(entry.declared_in, "src/lib.rs");
        assert_eq!(entry.line, 1);
        assert_eq!(
            entry.conventional_path_candidates.as_deref(),
            Some(&["src/type.rs".to_owned(), "src/type/mod.rs".to_owned()][..])
        );
    }

    #[test]
    fn module_map_withholds_candidates_for_possible_conditional_path_overrides() {
        let contents = concat!(
            "#[cfg_attr(unix, path=\"unix_impl.rs\")]\n",
            "mod platform;\n",
            "#[cfg_attr(\n",
            "    unix,\n",
            "    cfg_attr(feature = \"alt\", path\n",
            "        = \"alternate.rs\")\n",
            ")]\n",
            "mod nested;\n",
            "#[cfg_attr(unix, allow(dead_code))]\n",
            "#[doc = \"path = not a path override\"]\n",
            "mod ordinary;\n",
        );
        let map = collect_repository_module_map_with_sources(
            "modules",
            |_| Ok(search_locations("src/lib.rs", contents)),
            |_| Ok(contents.to_owned()),
        )
        .unwrap();

        let by_name = |name| map.modules.iter().find(|entry| entry.name == name).unwrap();
        assert_eq!(map.modules.len(), 3);
        assert_eq!(by_name("platform").conventional_path_candidates, None);
        assert_eq!(by_name("nested").conventional_path_candidates, None);
        assert_eq!(
            by_name("ordinary").conventional_path_candidates.as_deref(),
            Some(
                &[
                    "src/ordinary.rs".to_owned(),
                    "src/ordinary/mod.rs".to_owned()
                ][..]
            )
        );
    }

    #[test]
    fn multiline_braced_attributes_keep_following_modules_visible() {
        let contents = concat!(
            "#[doc = concat! {\n",
            "    \"first\", \"second\"\n",
            "}]\n",
            "mod documented;\n",
            "#[cfg(unix)] mod inline {\n",
            "    #[doc = concat! {\n",
            "        \"inside\"\n",
            "    }]\n",
            "    mod nested;\n",
            "}\n",
            "mod sibling;\n",
        );
        let map = collect_repository_module_map_with_sources(
            "modules",
            |_| Ok(search_locations("src/lib.rs", contents)),
            |_| Ok(contents.to_owned()),
        )
        .unwrap();
        assert_eq!(
            map.modules
                .iter()
                .map(|entry| (entry.name.as_str(), entry.line))
                .collect::<Vec<_>>(),
            [("documented", 4), ("sibling", 11)]
        );
        assert!(map
            .modules
            .iter()
            .all(|entry| entry.conventional_path_candidates.is_some()));
    }

    #[test]
    #[cfg(unix)]
    fn module_map_does_not_merge_a_native_path_with_a_distinct_utf8_path() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let native = PathBuf::from(OsString::from_vec(b"src/part-\xff.rs".to_vec()));
        let valid = PathBuf::from("src/part-�.rs");
        assert_eq!(native.to_string_lossy(), valid.to_str().unwrap());
        let map = collect_repository_module_map_with_sources(
            "Find parser",
            |_| {
                Ok(vec![
                    WorkspaceSearchLocation {
                        path: native.clone(),
                        line: 1,
                    },
                    WorkspaceSearchLocation {
                        path: valid.clone(),
                        line: 1,
                    },
                ])
            },
            |path| {
                assert_eq!(path, valid);
                Ok("mod parser;\n".into())
            },
        )
        .unwrap();

        assert_eq!(map.stale_skipped, 1);
        assert_eq!(map.files_examined, 1);
        assert_eq!(map.modules.len(), 1);
        assert_eq!(map.modules[0].declared_in, valid.to_str().unwrap());
        assert_eq!(map.modules[0].name, "parser");
    }

    #[test]
    fn source_file_cap_keeps_later_conventional_root_declarations() {
        let root = "src/lib.rs";
        let mut files: Vec<_> = (0..MAX_REPOSITORY_MAP_FILES)
            .map(|index| format!("src/a{index:03}.rs"))
            .collect();
        files.push(root.to_owned());
        let mut reads = Vec::new();
        let map = collect_repository_module_map_with_sources(
            "Locate frontend",
            |_| {
                Ok(files
                    .iter()
                    .map(|path| WorkspaceSearchLocation {
                        path: path.into(),
                        line: 1,
                    })
                    .collect())
            },
            |path| {
                let name = path.to_str().unwrap();
                reads.push(name.to_owned());
                Ok(if name == root {
                    "mod frontend;"
                } else {
                    "mod unrelated;"
                }
                .to_owned())
            },
        )
        .unwrap();
        assert_eq!(reads.len(), MAX_REPOSITORY_MAP_FILES);
        assert_eq!(reads.first().unwrap(), root);
        assert_eq!(reads[1], "src/a000.rs");
        assert_eq!(reads.last().unwrap(), "src/a062.rs");
        assert!(map.truncated);
        assert_eq!(map.modules[0].declared_in, root);
        assert_eq!(map.modules[0].name, "frontend");
        assert_eq!(
            map.modules[0]
                .conventional_path_candidates
                .as_ref()
                .unwrap()[0],
            "src/frontend.rs"
        );
    }

    #[test]
    fn source_file_cap_prefers_shallower_non_roots_and_preserves_native_ties() {
        let deep_count = MAX_REPOSITORY_MAP_FILES - 4;
        let mut files: Vec<_> = (0..deep_count)
            .rev()
            .map(|index| format!("a/deep/a{index:03}.rs"))
            .collect();
        files.extend(
            ["z/z.rs", "z/a.rs", "z/deeper/lib.rs", "a/deep/main.rs"]
                .into_iter()
                .map(str::to_owned),
        );
        let collect = |files: &[String]| {
            let mut reads = Vec::new();
            let map = collect_repository_module_map_with_sources(
                "Locate target",
                |_| {
                    Ok(files
                        .iter()
                        .map(|path| WorkspaceSearchLocation {
                            path: path.into(),
                            line: 1,
                        })
                        .collect())
                },
                |path| {
                    reads.push(path.to_path_buf());
                    Ok(if path == Path::new("z/a.rs") {
                        "mod target;"
                    } else {
                        "mod other;"
                    }
                    .to_owned())
                },
            )
            .unwrap();
            (reads, map)
        };

        // At the cap, the complete traversal is still in native path order.
        let (reads, map) = collect(&files);
        let mut expected: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        expected.sort();
        assert_eq!(reads, expected);
        assert_eq!(map.files_examined, MAX_REPOSITORY_MAP_FILES);

        // Adding one deeper candidate activates the priority order and it
        // cannot displace either shallower declaration source.
        let omitted = PathBuf::from("a/deep/z.rs");
        files.push(omitted.to_str().unwrap().to_owned());
        let (reads, map) = collect(&files);
        assert_eq!(map.files_examined, MAX_REPOSITORY_MAP_FILES);
        assert!(map.truncated);
        assert_eq!(
            reads[..5],
            [
                "a/deep/main.rs",
                "z/deeper/lib.rs",
                "z/a.rs",
                "z/z.rs",
                "a/deep/a000.rs"
            ]
            .map(PathBuf::from)
        );
        assert_eq!(reads.last().unwrap(), &PathBuf::from("a/deep/a059.rs"));
        assert!(!reads.contains(&omitted));
        assert_eq!(map.modules[0].declared_in, "z/a.rs");
        assert_eq!(
            map.modules[0]
                .conventional_path_candidates
                .as_ref()
                .unwrap()[0],
            "z/a/target.rs"
        );
    }

    #[test]
    fn module_map_ignores_block_comments_raw_strings_and_inline_children() {
        let contents = concat!(
            "/* module-like text\n",
            "mod block_comment;\n",
            "*/\n",
            "const EXAMPLE: &str = r###\"\n",
            "mod raw_string;\n",
            "\"###;\n",
            "mod outer {\n",
            "    mod inline_child;\n",
            "}\n",
            "pub mod real_child;\n",
        );
        let locations = search_locations("src/lib.rs", contents);
        let map = collect_repository_module_map_with_sources(
            "Locate modules",
            |_| Ok(locations.clone()),
            |_| Ok(contents.to_owned()),
        )
        .expect("comments and nested inline declarations are ignored");

        assert_eq!(map.modules.len(), 1);
        assert_eq!(map.modules[0].name, "real_child");
        assert!(map.modules.iter().all(|entry| {
            !["block_comment", "raw_string", "inline_child"].contains(&entry.name.as_str())
        }));
    }

    #[test]
    fn parenthesis_and_bracket_macro_tokens_are_not_module_declarations() {
        let contents = concat!(
            "macro_rules! round (\n",
            "    () => (\n",
            "        mod round_tokens;\n",
            "    );\n",
            ");\n",
            "macro_rules! square [\n",
            "    () => [\n",
            "        pub mod bracket_tokens;\n",
            "    ];\n",
            "];\n",
            "#[cfg(all())]\n",
            "pub mod actual;\n",
        );
        let locations = search_locations("src/lib.rs", contents);
        let map = collect_repository_module_map_with_sources(
            "Locate modules",
            |_| Ok(locations.clone()),
            |_| Ok(contents.to_owned()),
        )
        .unwrap();

        let entries: Vec<_> = map
            .modules
            .iter()
            .map(|entry| (entry.name.as_str(), entry.line))
            .collect();
        assert_eq!(entries, [("actual", 12)]);
        assert_eq!(
            map.modules[0]
                .conventional_path_candidates
                .as_ref()
                .unwrap()[0],
            "src/actual.rs"
        );
    }

    #[test]
    fn same_line_outer_attributes_keep_declarations_and_conservative_path_candidates() {
        let contents = concat!(
            "#[cfg(all())] pub mod conventional;\n",
            "#[allow(dead_code)] #[path = \"custom_target.rs\"] mod renamed;\n",
            "#[cfg_attr(\n",
            "    all(), path = \"conditional_target.rs\"\n",
            ")] mod conditional;\n",
            "#[path = \"never_read.rs\"] mod nested { mod inner; }\n",
            "mod ordinary;\n",
        );
        let locations = search_locations("src/lib.rs", contents);
        let map = collect_repository_module_map_with_sources(
            "Locate modules",
            |_| Ok(locations.clone()),
            |_| Ok(contents.to_owned()),
        )
        .unwrap();

        let entries: Vec<_> = map
            .modules
            .iter()
            .map(|entry| {
                (
                    entry.name.as_str(),
                    entry.line,
                    &entry.conventional_path_candidates,
                )
            })
            .collect();
        assert_eq!(
            entries,
            [
                (
                    "conventional",
                    1,
                    &Some(vec![
                        "src/conventional.rs".into(),
                        "src/conventional/mod.rs".into()
                    ])
                ),
                ("renamed", 2, &None),
                ("conditional", 5, &None),
                (
                    "ordinary",
                    7,
                    &Some(vec!["src/ordinary.rs".into(), "src/ordinary/mod.rs".into()])
                ),
            ]
        );
    }

    #[test]
    fn bracketed_tokens_in_an_attributed_macro_do_not_become_module_declarations() {
        let contents = concat!(
            "macro_rules! discard { ($($tokens:tt)*) => {} }\n",
            "#[cfg(all())] discard! { [\n",
            "    mod phantom;\n",
            "] }\n",
            "mod ordinary;\n",
        );
        let locations = search_locations("src/lib.rs", contents);
        let map = collect_repository_module_map_with_sources(
            "Locate modules",
            |_| Ok(locations.clone()),
            |_| Ok(contents.to_owned()),
        )
        .unwrap();

        let names: Vec<_> = map
            .modules
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["ordinary"]);
        let ordinary = &map.modules[0];
        assert_eq!(ordinary.line, 5);
        assert_eq!(
            ordinary.conventional_path_candidates.as_ref().unwrap()[0],
            "src/ordinary.rs"
        );
    }

    #[test]
    fn bracket_delimited_macro_after_an_attribute_does_not_emit_a_module() {
        let contents = concat!(
            "macro_rules! discard { ($($tokens:tt)*) => {} }\n",
            "#[cfg(all())] discard! [\n",
            "    mod phantom;\n",
            "];\n",
            "mod ordinary;\n",
        );
        let locations = search_locations("src/lib.rs", contents);
        let map = collect_repository_module_map_with_sources(
            "Locate modules",
            |_| Ok(locations.clone()),
            |_| Ok(contents.to_owned()),
        )
        .unwrap();

        let names: Vec<_> = map
            .modules
            .iter()
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(names, ["ordinary"]);
        assert_eq!(map.modules[0].line, 5);
        assert_eq!(
            map.modules[0]
                .conventional_path_candidates
                .as_ref()
                .unwrap()[0],
            "src/ordinary.rs"
        );
    }

    #[test]
    fn malformed_unicode_character_escape_does_not_hide_later_modules() {
        let contents = "let invalid = '\\u{not_hex}';\nmod visible;\n";
        let locations = search_locations("src/lib.rs", contents);
        let map = collect_repository_module_map_with_sources(
            "Locate visible module",
            |_| Ok(locations.clone()),
            |_| Ok(contents.to_owned()),
        )
        .expect("invalid escape does not prevent later declarations from being scanned");

        assert_eq!(map.modules.len(), 1);
        assert_eq!(map.modules[0].name, "visible");
    }

    #[test]
    fn module_map_skips_stale_unsafe_and_non_rust_locations() {
        let mut read_count = 0;
        let locations = vec![
            WorkspaceSearchLocation {
                path: PathBuf::from("src/lib.rs"),
                line: 1,
            },
            WorkspaceSearchLocation {
                path: PathBuf::from("../outside.rs"),
                line: 1,
            },
            WorkspaceSearchLocation {
                path: PathBuf::from("/tmp/outside.rs"),
                line: 1,
            },
            WorkspaceSearchLocation {
                path: PathBuf::from("README.md"),
                line: 1,
            },
        ];
        let map = collect_repository_module_map_with_sources(
            "Locate parser",
            |_| Ok(locations.clone()),
            |_| {
                read_count += 1;
                Ok("pub use current;\n".to_owned())
            },
        )
        .expect("unsafe and stale hits are skipped");

        assert_eq!(read_count, 1);
        assert_eq!(map.stale_skipped, 4);
        assert!(map.modules.is_empty());
    }

    #[test]
    fn module_map_bounds_entry_and_file_counts() {
        let contents = (0..MAX_REPOSITORY_MAP_ENTRIES + 1)
            .map(|index| format!("pub mod item_{index};"))
            .collect::<Vec<_>>()
            .join("\n");
        let locations = search_locations("src/lib.rs", &contents);
        let bounded = collect_repository_module_map_with_sources(
            "Locate item_127",
            |_| Ok(locations.clone()),
            |_| Ok(contents.clone()),
        )
        .expect("large module lists are truncated");

        assert!(bounded.modules.len() <= MAX_REPOSITORY_MAP_ENTRIES);
        assert!(bounded.bytes <= MAX_REPOSITORY_MAP_CONTEXT_BYTES);
        assert!(bounded.truncated);
        assert_eq!(bounded.modules[0].name, "item_127");

        let locations = (0..MAX_REPOSITORY_MAP_FILES + 1)
            .map(|index| WorkspaceSearchLocation {
                path: PathBuf::from(format!("src/module_{index}.rs")),
                line: 1,
            })
            .collect::<Vec<_>>();
        let mut reads = 0;
        let file_bounded = collect_repository_module_map_with_sources(
            "Locate module",
            |_| Ok(locations.clone()),
            |_| {
                reads += 1;
                Ok("pub mod nested;\n".to_owned())
            },
        )
        .expect("module map stops at the file limit");
        assert_eq!(file_bounded.files_examined, MAX_REPOSITORY_MAP_FILES);
        assert_eq!(reads, MAX_REPOSITORY_MAP_FILES);
        assert!(file_bounded.truncated);
    }

    #[test]
    fn module_map_stops_after_its_source_byte_budget_plus_one_file_read() {
        const ONE_MIB: usize = 1024 * 1024;
        let contents = format!("pub mod large;\n{}", "x".repeat(ONE_MIB - 15));
        assert_eq!(contents.len(), ONE_MIB);
        let locations = (0..4)
            .map(|index| WorkspaceSearchLocation {
                path: PathBuf::from(format!("src/module_{index}.rs")),
                line: 1,
            })
            .collect::<Vec<_>>();
        let mut reads = 0;
        let map = collect_repository_module_map_with_sources(
            "Locate large module",
            |_| Ok(locations.clone()),
            |_| {
                reads += 1;
                Ok(contents.clone())
            },
        )
        .expect("source byte budget truncates safely");

        assert_eq!(reads, 3);
        assert_eq!(map.files_examined, 3);
        assert_eq!(map.source_bytes_read, 3 * ONE_MIB);
        assert!(map.truncated);
    }

    #[test]
    fn module_map_reports_stale_and_oversized_search_results() {
        let stale = collect_repository_module_map_with_sources(
            "Find parser",
            |_| {
                Ok(vec![WorkspaceSearchLocation {
                    path: PathBuf::from("src/lib.rs"),
                    line: 1,
                }])
            },
            |_| Ok("pub use current;\n".to_owned()),
        )
        .expect("stale module hits are skipped");
        assert_eq!(stale.stale_skipped, 1);
        assert!(stale.modules.is_empty());

        let oversized = collect_repository_module_map_with_sources(
            "Find parser",
            |_| {
                Err(RepositoryContextError::SearchFailed(
                    "search exceeds 16 MiB scan limit".to_owned(),
                ))
            },
            |_| unreachable!("oversized search does not read files"),
        )
        .expect("oversized search degrades to a truncated map");
        assert_eq!(oversized.oversized_skipped, 1);
        assert!(oversized.truncated);
        assert!(oversized.modules.is_empty());
        assert_eq!(
            oversized.bytes,
            serde_json::to_vec(&oversized.modules).unwrap().len()
        );
        assert_eq!(oversized.bytes, stale.bytes);
    }

    fn search_locations(path: &str, contents: &str) -> Vec<WorkspaceSearchLocation> {
        contents
            .lines()
            .enumerate()
            .filter(|(_, line)| line.contains(QUERY))
            .map(|(index, _)| WorkspaceSearchLocation {
                path: PathBuf::from(path),
                line: index + 1,
            })
            .collect()
    }
}
