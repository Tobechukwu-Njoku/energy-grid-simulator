//! Classify pull-request changes and check GitHub reviews for the current head.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;

use serde_json::Value;
use toml_edit::Item;

use crate::util::{Ctx, Finding, git, is_sha};
use crate::workflows::{Policy, spoofed_gate_names};

type MetaArgs = syn::punctuated::Punctuated<syn::Meta, syn::Token![,]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    Docs,
    Product,
    Policy,
}

pub(crate) const POLICY_PATTERNS: &[&str] = &[
    "/.github/",
    "/.githooks/",
    "/xtask/",
    "/docs/process/",
    "/docs/security/",
    "AGENTS.md",
    "CLAUDE.md",
    "CLAUDE.local.md",
    ".claude/",
    "/CONTRIBUTING.md",
    "/SECURITY.md",
    "/deny.toml",
    "/docs/architecture/adr/0001-repo-layout-and-ci-gates.md",
    "Cargo.toml",
    "Cargo.lock",
    "manifest.toml",
    "sources.tsv",
    "clippy.toml",
    ".clippy.toml",
    "rustfmt.toml",
    ".rustfmt.toml",
    "rust-toolchain",
    "rust-toolchain.toml",
    "build.rs",
    "security/",
    "security.rs",
    "provenance/",
    "provenance.rs",
    "data-rules/",
    "data-rules.md",
    "data_rules.rs",
    "migrations/",
    "schema-migrations/",
    ".cargo/",
    ".config/",
];

pub(crate) fn is_policy_path(path: &str) -> bool {
    POLICY_PATTERNS.iter().any(|pattern| {
        if let Some(anchored) = pattern.strip_prefix('/') {
            if anchored.ends_with('/') {
                path.starts_with(anchored)
            } else {
                path == anchored
            }
        } else if let Some(directory) = pattern.strip_suffix('/') {
            path.rsplit_once('/')
                .is_some_and(|(parent, _)| parent.split('/').any(|part| part == directory))
        } else {
            path.rsplit('/').next() == Some(*pattern)
        }
    })
}

fn tier(path: &str) -> Tier {
    if is_policy_path(path) {
        Tier::Policy
    } else if (!path.contains('/') && path.ends_with(".md"))
        || (path.starts_with("archive/") && path.ends_with(".md"))
        || (["docs/", "notes/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
            && [".md", ".txt"].iter().any(|suffix| path.ends_with(suffix)))
    {
        Tier::Docs
    } else {
        Tier::Product
    }
}

fn classify<'a>(paths: impl IntoIterator<Item = &'a str>) -> Tier {
    paths.into_iter().map(tier).max().unwrap_or(Tier::Docs)
}

pub(crate) fn in_rust_tree(path: &str) -> bool {
    ["crates/", "spikes/", "xtask/"]
        .iter()
        .any(|prefix| path.starts_with(prefix))
}

fn is_integration_test(path: &str, root_package: bool) -> bool {
    let mut parts = path.split('/');
    match parts.next() {
        Some("tests") => root_package,
        Some("xtask") => parts.next() == Some("tests"),
        Some("crates" | "spikes") => parts.nth(1) == Some("tests"),
        _ => false,
    }
}

fn is_test_only(attrs: &[syn::Attribute]) -> bool {
    fn requires_test(meta: &syn::Meta) -> bool {
        match meta {
            syn::Meta::Path(path) => path.is_ident("test"),
            syn::Meta::List(list) if list.path.is_ident("all") => list
                .parse_args_with(MetaArgs::parse_terminated)
                .is_ok_and(|args| args.iter().any(requires_test)),
            _ => false,
        }
    }

    attrs.iter().any(|attr| {
        attr.path().is_ident("cfg")
            && attr
                .parse_args::<syn::Meta>()
                .is_ok_and(|meta| requires_test(&meta))
    })
}

fn external_test_modules(
    path: &Path,
    source: &str,
    files: &HashSet<&Path>,
    tests: &mut HashSet<std::path::PathBuf>,
) {
    fn visit(
        items: &[syn::Item],
        directory: &Path,
        path_base: &Path,
        test_only: bool,
        files: &HashSet<&Path>,
        tests: &mut HashSet<std::path::PathBuf>,
    ) {
        for item in items {
            let syn::Item::Mod(module) = item else {
                continue;
            };
            let test_only = test_only || is_test_only(&module.attrs);
            let name = module.ident.to_string();
            let name = name.strip_prefix("r#").unwrap_or(&name);
            let explicit = module
                .attrs
                .iter()
                .find(|attr| attr.path().is_ident("path"));
            let explicit = match explicit {
                Some(attr) => match &attr.meta {
                    syn::Meta::NameValue(value) => match &value.value {
                        syn::Expr::Lit(syn::ExprLit {
                            lit: syn::Lit::Str(path),
                            ..
                        }) => Some(path_base.join(path.value())),
                        _ => continue,
                    },
                    _ => continue,
                },
                None => None,
            };
            if let Some((_, items)) = &module.content {
                let directory = explicit.unwrap_or_else(|| directory.join(name));
                visit(items, &directory, &directory, test_only, files, tests);
            } else if test_only {
                if let Some(path) = explicit {
                    if files.contains(path.as_path()) {
                        tests.insert(path);
                    }
                    continue;
                }
                let flat = directory.join(format!("{name}.rs"));
                let nested = directory.join(name).join("mod.rs");
                match (
                    files.contains(flat.as_path()),
                    files.contains(nested.as_path()),
                ) {
                    (true, false) => {
                        tests.insert(flat);
                    }
                    (false, true) => {
                        tests.insert(nested);
                    }
                    _ => {}
                }
            }
        }
    }

    let Ok(source) = syn::parse_file(source) else {
        return;
    };
    let Some(parent) = path.parent() else { return };
    let directory = match path.file_name().and_then(|name| name.to_str()) {
        Some("lib.rs" | "main.rs" | "mod.rs") => parent.to_path_buf(),
        _ => parent.join(path.file_stem().unwrap_or_default()),
    };
    visit(
        &source.items,
        &directory,
        parent,
        is_test_only(&source.attrs),
        files,
        tests,
    );
}

/// Render code tokens without the doc attributes produced from doc comments.
fn code_tokens(stream: proc_macro2::TokenStream) -> proc_macro2::TokenStream {
    use proc_macro2::{Delimiter, Group, TokenTree};

    fn is_doc(group: &Group) -> bool {
        group.delimiter() == Delimiter::Bracket
            && matches!(
                group.stream().into_iter().next(),
                Some(TokenTree::Ident(ident)) if ident == "doc"
            )
    }

    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut code = proc_macro2::TokenStream::new();
    let mut index = 0;
    while index < tokens.len() {
        // `///` and `//!` arrive as `#[doc = ...]` and `#![doc = ...]`.
        if let TokenTree::Punct(hash) = &tokens[index]
            && hash.as_char() == '#'
        {
            let bang = matches!(
                tokens.get(index + 1),
                Some(TokenTree::Punct(punct)) if punct.as_char() == '!'
            );
            let group = index + 1 + usize::from(bang);
            if let Some(TokenTree::Group(attr)) = tokens.get(group)
                && is_doc(attr)
            {
                index = group + 1;
                continue;
            }
        }
        let token = match &tokens[index] {
            TokenTree::Group(group) => {
                Group::new(group.delimiter(), code_tokens(group.stream())).into()
            }
            token => token.clone(),
        };
        code.extend(std::iter::once(token));
        index += 1;
    }
    code
}

fn rust_source_changed(before: &str, after: &str) -> bool {
    let tokens = |source: &str| {
        source
            .parse::<proc_macro2::TokenStream>()
            .map(|stream| code_tokens(stream).to_string())
    };
    matches!((tokens(before), tokens(after)), (Ok(old), Ok(new)) if old != new)
}

fn rust_test_items(source_text: &str, integration: bool) -> Option<Vec<String>> {
    use proc_macro2::{Delimiter, TokenStream, TokenTree};
    use quote::ToTokens as _;
    use syn::visit::Visit as _;

    fn is_test_attribute(meta: &syn::Meta) -> bool {
        meta.path().segments.last().is_some_and(|segment| {
            segment.ident == "test" || segment.ident == "rstest" || segment.ident == "test_case"
        })
    }

    fn contains_test_marker(tokens: TokenStream) -> bool {
        let mut after_hash = false;
        for token in tokens {
            if let TokenTree::Group(group) = &token {
                let inner = group.stream();
                if (after_hash
                    && group.delimiter() == Delimiter::Bracket
                    && matches!(syn::parse2::<syn::Ident>(inner.clone()), Ok(ident) if ident == "test"))
                    || contains_test_marker(inner)
                {
                    return true;
                }
            }
            after_hash = matches!(token, TokenTree::Punct(punct) if punct.as_char() == '#');
        }
        false
    }

    struct TestItems {
        tokens: Vec<String>,
        integration: bool,
        in_test_module: bool,
    }

    impl<'ast> syn::visit::Visit<'ast> for TestItems {
        fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
            let marked = item.attrs.iter().any(|attr| {
                is_test_attribute(&attr.meta)
                    || (attr.path().is_ident("cfg_attr")
                        && attr
                            .parse_args_with(MetaArgs::parse_terminated)
                            .is_ok_and(|args| {
                                matches!(args.first(), Some(syn::Meta::Path(path)) if path.is_ident("test"))
                                    && args.iter().skip(1).any(is_test_attribute)
                            }))
            });
            if marked || (self.integration && self.in_test_module) {
                self.tokens
                    .push(code_tokens(item.to_token_stream()).to_string());
            } else {
                syn::visit::visit_item_fn(self, item);
            }
        }

        fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
            if self.integration
                && item.ident.is_none()
                && contains_test_marker(item.mac.tokens.clone())
            {
                self.tokens
                    .push(code_tokens(item.to_token_stream()).to_string());
            }
        }

        fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
            if !self.integration && item.content.is_some() && is_test_only(&item.attrs) {
                self.tokens
                    .push(code_tokens(item.to_token_stream()).to_string());
                return;
            }
            let enclosing_test_module = self.in_test_module;
            self.in_test_module |= is_test_only(&item.attrs);
            syn::visit::visit_item_mod(self, item);
            self.in_test_module = enclosing_test_module;
        }
    }

    let source = syn::parse_file(source_text).ok()?;
    let in_test_module = is_test_only(&source.attrs);
    if !integration && in_test_module {
        return Some(vec![code_tokens(source.to_token_stream()).to_string()]);
    }
    let mut tests = TestItems {
        tokens: Vec::new(),
        integration,
        in_test_module,
    };
    tests.visit_file(&source);
    Some(tests.tokens)
}

fn rust_test_changed(before: &str, after: &str, integration: bool) -> bool {
    let (Some(before), Some(after)) = (
        rust_test_items(before, integration),
        rust_test_items(after, integration),
    ) else {
        return false;
    };
    let mut unchanged = HashMap::new();
    for tokens in before {
        *unchanged.entry(tokens).or_insert(0usize) += 1;
    }
    for tokens in after {
        match unchanged.get_mut(&tokens) {
            Some(count) if *count > 0 => *count -= 1,
            _ => return true,
        }
    }
    false
}

/// A conventional `feat` or `fix` title, with an optional scope and `!`,
/// compared after trimming and lowercasing.
fn is_feat_or_fix(title: &str) -> bool {
    let title = title.trim().to_ascii_lowercase();
    let Some((prefix, _)) = title.split_once(':') else {
        return false;
    };
    let prefix = prefix.trim_end();
    let prefix = prefix.strip_suffix('!').unwrap_or(prefix);
    let kind = match prefix.split_once('(') {
        Some((kind, scope)) if scope.ends_with(')') && scope.len() > 1 => kind,
        _ => prefix,
    };
    matches!(kind, "feat" | "fix")
}

/// Pull-request fields shared with the attribution check.
pub struct PullRequest {
    /// GitHub repository in owner/name form.
    pub repository: String,
    /// Pull request number within the repository.
    pub number: u64,
    head: String,
    author: String,
}

impl PullRequest {
    /// Read GitHub's event metadata.
    ///
    /// # Errors
    ///
    /// Fails when a required field is missing or malformed.
    pub fn from_event(event: &Value) -> Result<Self, String> {
        let pull = &event["pull_request"];
        let head = pull["head"]["sha"].as_str().unwrap_or_default();
        let number = pull["number"].as_u64().ok_or("event: no PR number")?;
        let author = pull["user"]["login"].as_str().unwrap_or_default();
        let repository = event["repository"]["full_name"]
            .as_str()
            .unwrap_or_default();
        let name_ok = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        };
        if !is_sha(head)
            || !name_ok(author)
            || !repository
                .split_once('/')
                .is_some_and(|(owner, name)| name_ok(owner) && name_ok(name))
        {
            return Err("invalid pull request event fields".to_owned());
        }
        Ok(Self {
            repository: repository.to_owned(),
            number,
            head: head.to_owned(),
            author: author.to_owned(),
        })
    }

    fn endpoint(&self) -> String {
        format!("repos/{}/pulls/{}", self.repository, self.number)
    }
}

fn gh(args: &[&str]) -> Result<Value, String> {
    let output = Command::new("gh")
        .arg("api")
        .args(args)
        .output()
        .map_err(|error| format!("gh: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "gh api failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|error| format!("gh api response: {error}"))
}

/// Whether `approver` (from trusted policy) approved the current head and
/// has not since requested changes or had the approval dismissed. Only that
/// one account counts: other people, bots and the PR author never do.
fn approval_findings(pull: &PullRequest, approver: &str, reviews: &[&Value]) -> Vec<Finding> {
    if pull.author.eq_ignore_ascii_case(approver) {
        return vec![Finding::general(format!(
            "{approver} authored this PR and cannot approve it; open it from another account"
        ))];
    }
    // GitHub lists reviews in chronological order. A comment or pending draft
    // does not supersede a decision; a later decision on any SHA does.
    let mut approved = false;
    for review in reviews {
        let (Some(login), Some(state)) =
            (review["user"]["login"].as_str(), review["state"].as_str())
        else {
            continue;
        };
        if login.eq_ignore_ascii_case(approver) && !matches!(state, "COMMENTED" | "PENDING") {
            approved =
                state == "APPROVED" && review["commit_id"].as_str() == Some(pull.head.as_str());
        }
    }
    if approved {
        Vec::new()
    } else {
        vec![Finding::general(format!(
            "needs an APPROVED review from {approver} on the current head"
        ))]
    }
}

fn paths(listing: &str) -> impl Iterator<Item = &str> {
    listing.split_terminator('\0')
}

fn has_test_change(
    listing: &str,
    root_package: bool,
    mut read: impl FnMut(&str) -> Result<(String, String), String>,
) -> Result<bool, String> {
    for path in paths(listing) {
        if path.ends_with(".rs") {
            let integration = is_integration_test(path, root_package);
            if integration || in_rust_tree(path) {
                let (before, after) = read(path)?;
                if rust_test_changed(&before, &after, integration) {
                    return Ok(true);
                }
            }
        } else if (in_rust_tree(path) || path.starts_with("tests/"))
            && path.ends_with(".py")
            && path
                .rsplit('/')
                .next()
                .is_some_and(|file| file.starts_with("test_"))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_external_test_change(
    candidates: &str,
    listing: &str,
    mut read: impl FnMut(&str) -> Result<String, String>,
    mut changed: impl FnMut(&str) -> Result<bool, String>,
) -> Result<bool, String> {
    let candidates: HashSet<_> = paths(candidates)
        .filter(|path| {
            in_rust_tree(path) && path.ends_with(".rs") && !is_integration_test(path, false)
        })
        .map(Path::new)
        .collect();
    if candidates.is_empty() {
        return Ok(false);
    }
    let files: HashSet<_> = paths(listing)
        .filter(|path| in_rust_tree(path) && path.ends_with(".rs"))
        .map(Path::new)
        .collect();
    let mut tests = HashSet::new();
    for path in &files {
        let source = read(path.to_str().expect("paths came from strings"))?;
        if source.contains("cfg") && source.contains("test") {
            external_test_modules(path, &source, &files, &mut tests);
        }
    }
    for path in tests {
        if candidates.contains(path.as_path())
            && changed(path.to_str().expect("paths came from strings"))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check the current PR's net changes and reviews using policy from main.
///
/// # Errors
///
/// Fails if Git or GitHub cannot provide the current PR data or the trusted
/// policy cannot be loaded.
pub fn check(ctx: &Ctx, main: &str, pull: &PullRequest) -> Result<Vec<Finding>, String> {
    let current = gh(&[&pull.endpoint()])?;
    if current["head"]["sha"].as_str() != Some(&pull.head)
        || current["base"]["ref"].as_str() != Some("main")
        || current["state"].as_str() != Some("open")
    {
        return Err("PR is no longer open on this head against main".to_owned());
    }
    let title = current["title"]
        .as_str()
        .ok_or("GitHub response: no PR title")?;
    let merged = git(&ctx.repo, &["merge-tree", "--write-tree", main, &pull.head])?;
    let merged = String::from_utf8_lossy(&merged);
    let merged = merged.trim();
    if !is_sha(merged) {
        return Err("git merge-tree did not return a merge result tree".to_owned());
    }
    let changes = git(
        &ctx.repo,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            main,
            merged,
            "--",
        ],
    )?;
    let changes = String::from_utf8_lossy(&changes);
    let tier = classify(paths(&changes));
    println!("Review tier {}", tier as u8);

    let policy = Policy::load(ctx)?;
    let listing = git(
        &ctx.repo,
        &[
            "ls-tree",
            "-r",
            "-z",
            "--name-only",
            merged,
            "--",
            ".github/workflows/",
        ],
    )?;
    let mut workflows = Vec::new();
    for name in paths(&String::from_utf8_lossy(&listing)) {
        if name.ends_with(".yml") || name.ends_with(".yaml") {
            let body = git(&ctx.repo, &["show", &format!("{merged}:{name}")])?;
            workflows.push((name.to_owned(), String::from_utf8_lossy(&body).into_owned()));
        }
    }
    let mut findings = spoofed_gate_names(&workflows, &policy.protected_gates());

    if is_feat_or_fix(title) {
        let test_candidates = git(
            &ctx.repo,
            &[
                "diff",
                "--name-only",
                "-z",
                "--diff-filter=AM",
                "--no-renames",
                "--no-ext-diff",
                main,
                merged,
                "--",
            ],
        )?;
        let test_candidates = String::from_utf8_lossy(&test_candidates);
        let mut root_package = false;
        if paths(&test_candidates).any(|path| path.starts_with("tests/") && path.ends_with(".rs")) {
            let manifest = git(&ctx.repo, &["show", &format!("{merged}:Cargo.toml")])?;
            let manifest = String::from_utf8_lossy(&manifest)
                .parse::<toml_edit::DocumentMut>()
                .map_err(|error| format!("Cargo.toml: {error}"))?;
            root_package = manifest.get("package").is_some_and(Item::is_table_like);
        }
        let read_versions = |path: &str| {
            let body = git(&ctx.repo, &["show", &format!("{merged}:{path}")])?;
            let base = git(
                &ctx.repo,
                &["ls-tree", main, "--", &format!(":(literal){path}")],
            )?;
            let before = if base.is_empty() {
                Vec::new()
            } else {
                git(&ctx.repo, &["show", &format!("{main}:{path}")])?
            };
            Ok((
                String::from_utf8_lossy(&before).into_owned(),
                String::from_utf8_lossy(&body).into_owned(),
            ))
        };
        let test_changed = has_test_change(&test_candidates, root_package, read_versions)?;
        if !test_changed {
            let files = git(&ctx.repo, &["ls-tree", "-r", "--name-only", "-z", merged])?;
            if !has_external_test_change(
                &test_candidates,
                &String::from_utf8_lossy(&files),
                |path| {
                    let body = git(&ctx.repo, &["show", &format!("{merged}:{path}")])?;
                    Ok(String::from_utf8_lossy(&body).into_owned())
                },
                |path| {
                    let (before, after) = read_versions(path)?;
                    Ok(rust_source_changed(&before, &after))
                },
            )? {
                findings.push(Finding::general(
                    "feat/fix PRs must add or modify test code",
                ));
            }
        }
    }
    if tier != Tier::Docs {
        let document = ctx.policy_toml("xtask/policy/repository.toml")?;
        let approver = document
            .get("review_approver")
            .and_then(Item::as_str)
            .ok_or("trusted policy: review_approver missing")?;
        let pages = gh(&[
            "--paginate",
            "--slurp",
            &format!("{}/reviews", pull.endpoint()),
        ])?;
        let mut reviews = Vec::new();
        for page in pages.as_array().ok_or("GitHub response: no pages")? {
            reviews.extend(page.as_array().ok_or("GitHub response: no reviews")?.iter());
        }
        findings.extend(approval_findings(pull, approver, &reviews));
    }
    Ok(findings)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn highest_changed_tier_wins() {
        assert_eq!(classify([]), Tier::Docs);
        for path in [
            "docs/requirements/STATUS.md",
            "notes/draft.txt",
            "README.md",
            "archive/reviews/old-review.md",
        ] {
            assert_eq!(classify([path]), Tier::Docs, "{path}");
        }
        for path in [
            "crates/network/src/lib.rs",
            "crates/domain/README.md",
            "spikes/data/REPORT.md",
            "spikes/example/model.py",
            "tests/acceptance/case.toml",
            "tests/README.md",
            "docs/model.json",
            "notes/sample.rs",
            "STATUS",
            "archive/reviews/old-review.txt",
            "apps/web/src/main.ts",
        ] {
            assert_eq!(classify(["docs/roadmap.md", path]), Tier::Product, "{path}");
        }
        for path in [
            ".github/workflows/ci.yml",
            "xtask/src/main.rs",
            "xtask/README.md",
            ".githooks/commit-msg",
            "deny.toml",
            "crates/domain/Cargo.toml",
            "Cargo.lock",
            "crates/api/src/security.rs",
            "spikes/data/sources.tsv",
            "spikes/data/manifest.toml",
            "docs/data-rules.md",
            "crates/api/migrations/0001.sql",
            "docs/process/team.md",
            "docs/security/ci-runner-policy.md",
            "AGENTS.md",
            "CLAUDE.md",
            "docs/requirements/AGENTS.md",
            "archive/reviews/CLAUDE.md",
            "crates/api/src/AGENTS.md",
            ".claude/skills/review/SKILL.md",
            "crates/domain/.claude/settings.json",
            "CLAUDE.local.md",
            "crates/domain/CLAUDE.local.md",
            ".config/nextest.toml",
            "crates/domain/.config/nextest.toml",
            "clippy.toml",
            "crates/domain/.clippy.toml",
            "rustfmt.toml",
            "crates/domain/.rustfmt.toml",
            "rust-toolchain",
            "crates/domain/rust-toolchain.toml",
            "crates/domain/build.rs",
            ".cargo/config.toml",
            "crates/domain/.cargo/config.toml",
        ] {
            assert_eq!(
                classify(["docs/roadmap.md", path, "crates/network/src/lib.rs"]),
                Tier::Policy,
                "{path}"
            );
        }
    }

    #[test]
    fn every_policy_pattern_sample_is_owned_by_policy_owner() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let text = std::fs::read_to_string(root.join(".github/CODEOWNERS")).expect("CODEOWNERS");
        let policy = std::fs::read_to_string(root.join("xtask/policy/repository.toml"))
            .expect("repository policy");
        let policy = policy
            .parse::<toml_edit::DocumentMut>()
            .expect("repository policy TOML");
        let owner = format!(
            "@{}",
            policy["policy_owner"].as_str().expect("policy_owner")
        );
        let (rules, invalid) = crate::repository::parse_codeowners(&text);
        assert!(invalid.is_empty(), "{invalid:?}");
        for &pattern in POLICY_PATTERNS {
            let sample = match pattern.strip_prefix('/') {
                Some(directory) if directory.ends_with('/') => format!("{directory}sample.rs"),
                Some(file) => file.to_owned(),
                None if pattern.ends_with('/') => format!("nested/{pattern}sample.rs"),
                None => format!("nested/{pattern}"),
            };
            let rule = rules
                .iter()
                .rev()
                .find(|rule| crate::repository::codeowners_match(&rule.pattern, &sample));
            assert!(
                rule.is_some_and(|rule| rule
                    .owners
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(&owner))),
                "the last CODEOWNERS rule matching `{sample}` (`{pattern}`) must name {owner}"
            );
        }
    }

    #[test]
    fn conventional_feat_and_fix_titles() {
        for title in [
            "feat: network",
            "fix(api): dispatch",
            "feat!: breaking",
            "fix(io)!: breaking",
            "  Feat: padded and capitalised",
            "FIX(Grid)!: upper case",
        ] {
            assert!(is_feat_or_fix(title), "{title}");
        }
        for title in [
            "docs: fix links",
            "feature: text",
            "fixing: text",
            "fix the grid",
            "feat(): text",
        ] {
            assert!(!is_feat_or_fix(title), "{title}");
        }
    }

    #[test]
    fn only_real_test_targets_in_supported_directories_count() {
        let test_source = |_: &str| Ok((String::new(), "#[test]\nfn grid() {}\n".to_owned()));
        for path in [
            "crates/domain/tests/grid.rs",
            "xtask/tests/common/mod.rs",
            "spikes/example/tests/grid.rs",
            "spikes/example/test_grid.py",
        ] {
            assert!(has_test_change(path, false, test_source).expect("test target"));
        }
        for path in [
            "tests/grid.rs",
            "crates/tests/grid.rs",
            "crates/domain/src/tests/grid.rs",
            "docs/tests/grid.rs",
            "tools/test_grid.py",
            "spikes/example/tests/grid.py",
            "tests/README.md",
            "tests/grid.js",
        ] {
            assert!(
                !has_test_change(path, false, |_| Ok((String::new(), String::new())))
                    .expect("non-test target")
            );
        }
        assert!(
            has_test_change("tests/grid.rs", true, test_source).expect("root integration test")
        );
    }

    #[test]
    fn integration_tests_require_code_inside_test_functions() {
        let changed = |before: &str, after: &str| {
            has_test_change("xtask/tests/grid.rs", false, |_| {
                Ok((before.to_owned(), after.to_owned()))
            })
            .expect("integration test change")
        };
        let source = "#[test] fn grid() { assert!(true); }";
        assert!(changed("", source));
        assert!(!changed("", "// #[test] fn fake() {}"));
        assert!(!changed("", "/* #[test]\nfn fake() {} */"));
        assert!(!changed(
            "#[test]\nfn grid() {\n    assert!(true);\n}",
            "#[test]\nfn grid() {\n    assert!(true); // explanation\n}"
        ));
        assert!(!changed(
            source,
            "#[test]\nfn grid() {\n    assert!(\n        true\n    );\n}"
        ));
        assert!(!changed(
            source,
            "/// Test docs\n#[test] fn grid() { /* setup */ assert!(true); }"
        ));
        assert!(changed(source, "#[test] fn grid() { assert!(false); }"));
        assert!(!changed(
            source,
            "#[test] fn grid() { assert!(true); } fn helper() -> u8 { 2 }"
        ));
        assert!(!changed(source, ""));
        assert!(!changed(
            "",
            "#[cfg(test)] mod tests { const LOAD: u8 = 1; }"
        ));
        assert!(changed(
            "#[cfg(test)] mod tests { fn nested() { let _ = 1; } }",
            "#[cfg(test)] mod tests { fn nested() { let _ = 2; } }"
        ));
        assert!(changed(
            "#[tokio::test] async fn flows() { assert!(true); }",
            "#[tokio::test] async fn flows() { assert!(false); }"
        ));
    }

    #[test]
    fn integration_tests_recognize_macro_invocations_and_test_attributes() {
        let changed = |before: &str, after: &str| rust_test_changed(before, after, true);
        let invocation = "suite! { case { # [test] fn grid() {} } }";
        assert!(changed("", invocation));
        assert!(changed(
            invocation,
            "suite! { case { #[test] fn grid() { run(); } } }"
        ));
        assert!(!changed(
            invocation,
            "suite! { case { #[test] fn grid() { /* note */ } } }"
        ));
        assert!(!changed("", "suite! { \"#[test]\" }"));
        assert!(!changed(
            "",
            "macro_rules! suite { () => { #[test] fn grid() {} } }"
        ));
        for attribute in ["rstest", "test_case(1)", "cfg_attr(test, test)"] {
            assert!(changed("", &format!("#[{attribute}] fn grid() {{}}")));
        }
        assert!(!changed(
            "",
            "#[cfg_attr(feature = \"extra\", test)] fn grid() {}"
        ));
    }

    #[test]
    fn test_module_cfg_requires_test_and_applies_to_files() {
        for integration in [false, true] {
            assert!(rust_test_changed(
                "",
                "#[cfg(all(unix, all(test, debug_assertions)))] mod grid { fn case() {} }",
                integration,
            ));
            assert!(rust_test_changed(
                "#![cfg(test)] fn case() {}",
                "#![cfg(test)] fn case() { run(); }",
                integration,
            ));
            assert!(!rust_test_changed(
                "",
                "#[cfg(all(unix, any(test, debug_assertions)))] mod grid { fn case() {} }",
                integration,
            ));
        }
    }

    #[test]
    fn inline_test_changes_must_overlap_test_items() {
        let changed = |before: &str, after: &str| {
            has_test_change("crates/domain/src/grid.rs", false, |_| {
                Ok((before.to_owned(), after.to_owned()))
            })
            .expect("inline test change")
        };
        let source = "#[tokio::test] async fn grid() { assert!(true); }";
        assert!(changed("", source));
        assert!(!changed(
            source,
            "#[tokio::test] async fn grid() { assert!(true); // explanation\n}"
        ));
        assert!(changed(
            source,
            "#[tokio::test] async fn grid() { assert!(false); }"
        ));
        assert!(!changed(
            source,
            "#[tokio::test] async fn grid() { assert!(true); } fn production() {}"
        ));
        assert!(!changed("", "#[cfg(test)] fn test_only_helper() {}"));
        assert!(changed(
            "#[cfg(test)] mod tests { fn helper() {} }",
            "#[cfg(test)] mod tests { fn helper() { assert!(true); } }"
        ));
        assert!(!changed(
            "#[cfg(test)] mod tests {}",
            "#[cfg(test)] mod tests { // fn fake() {}\n}"
        ));
    }

    #[test]
    fn external_test_modules_count_when_their_files_change() {
        let sources = [
            (
                "xtask/src/lib.rs",
                concat!(
                    r#"
                #[cfg(test)] mod flat;
                #[cfg(test)] mod nested;
                #[cfg(test)] mod unchanged;
                #[cfg(test)] "#,
                    "#",
                    r#"[path = "custom.rs"] mod renamed;
                mod production;
            "#
                ),
            ),
            ("xtask/src/flat.rs", ""),
            ("xtask/src/nested/mod.rs", ""),
            ("xtask/src/custom.rs", ""),
            ("xtask/src/renamed.rs", ""),
            ("xtask/src/production.rs", ""),
            ("xtask/src/unchanged.rs", ""),
            (
                "xtask/lib.rs",
                "#[cfg(test)] #[path = \"tests/grid.rs\"] mod grid;",
            ),
            ("xtask/tests/grid.rs", ""),
        ];
        let listing: String = sources
            .iter()
            .map(|(path, _)| format!("{path}\0"))
            .collect();
        let changed = |candidate| {
            has_external_test_change(
                candidate,
                &listing,
                |path| {
                    Ok(sources
                        .iter()
                        .find(|(name, _)| *name == path)
                        .unwrap()
                        .1
                        .to_owned())
                },
                |path| {
                    let before = "fn grid() {\n    assert!(true);\n}";
                    let after = if path == "xtask/src/unchanged.rs" {
                        "fn grid() {\n    assert!(true); // explanation\n}"
                    } else {
                        "fn grid() {\n    assert!(false);\n}"
                    };
                    Ok(rust_source_changed(before, after))
                },
            )
            .expect("external test change")
        };
        assert!(changed("xtask/src/flat.rs"));
        assert!(changed("xtask/src/nested/mod.rs"));
        assert!(changed("xtask/src/custom.rs"));
        assert!(!changed("xtask/src/unchanged.rs"));
        assert!(!changed("xtask/src/renamed.rs"));
        assert!(!changed("xtask/src/production.rs"));
        assert!(!changed("xtask/tests/grid.rs"));
    }

    #[test]
    fn only_the_policy_approver_on_the_current_head_counts() {
        let pull = PullRequest {
            repository: "example/project".to_owned(),
            number: 1,
            head: "current".to_owned(),
            author: "automated-machines".to_owned(),
        };
        let approver = "Tobechukwu-Njoku";
        let review = |login: &str, state: &str, commit: &str| json!({"user": {"login": login}, "state": state, "commit_id": commit});
        let passes = |reviews: &[&Value]| approval_findings(&pull, approver, reviews).is_empty();
        let owner = review("tobechukwu-njoku", "APPROVED", "current");

        assert!(!passes(&[]));
        assert!(!passes(&[&review("outsider", "APPROVED", "current")]));
        assert!(!passes(&[&review(
            "dependabot[bot]",
            "APPROVED",
            "current"
        )]));
        assert!(!passes(&[&review(
            "automated-machines",
            "APPROVED",
            "current"
        )]));
        assert!(!passes(&[&review("Tobechukwu-Njoku", "APPROVED", "old")]));
        assert!(passes(&[&owner]));
        assert!(passes(&[
            &review("Tobechukwu-Njoku", "APPROVED", "old"),
            &owner,
            &review("Tobechukwu-Njoku", "COMMENTED", "current"),
            &review("outsider", "CHANGES_REQUESTED", "current"),
        ]));
        for state in ["CHANGES_REQUESTED", "DISMISSED"] {
            assert!(!passes(&[
                &owner,
                &review("Tobechukwu-Njoku", state, "current")
            ]));
        }
        // GitHub marks a dismissed approval itself as DISMISSED.
        assert!(!passes(&[&review(
            "Tobechukwu-Njoku",
            "DISMISSED",
            "current"
        )]));
        // The approver cannot approve their own PR.
        let own = PullRequest {
            author: "Tobechukwu-Njoku".to_owned(),
            ..pull
        };
        assert!(!approval_findings(&own, approver, &[&owner]).is_empty());
    }
}
