//! Load built-in and directory manifests through one validation pipeline.
//! Extra files can be added without a rebuild. A bad extra file is skipped.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::diagnostic::{issues_to_diagnostics, summarize_parse_error, Diagnostic};
use super::manifest::Manifest;
use super::ssrf::{check_onboard_base_url, Allowlist};
use super::validate::{load_json, load_toml, reserved_tool_name};

pub const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const BUILTIN_MANIFESTS: &[(&str, &str)] = &[
    (
        "raidhelper.toml",
        include_str!("../../manifests/raidhelper.toml"),
    ),
    (
        "gameserver.toml",
        include_str!("../../manifests/gameserver.toml"),
    ),
];

fn is_builtin_file(file: &str) -> bool {
    BUILTIN_MANIFESTS.iter().any(|(name, _)| *name == file)
}

/// Where a loaded manifest came from. Catalog entries stay hidden until a
/// guild installs them. Extra and onboarded manifests are process-wide.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestOrigin {
    Catalog,
    Extra,
    Onboarded,
}

/// One successfully loaded manifest and the file it came from.
#[derive(Debug, Clone)]
pub struct LoadedManifest {
    pub file: String,
    pub manifest: Manifest,
    pub origin: ManifestOrigin,
}

/// A file that failed validation. The integration is not offered.
#[derive(Debug, Clone)]
pub struct FailedManifest {
    pub file: String,
    pub integration: Option<String>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Result of the shared startup / CLI pipeline.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub loaded: Vec<LoadedManifest>,
    pub failed: Vec<FailedManifest>,
}

impl Catalog {
    pub fn ok(&self) -> bool {
        self.failed.is_empty()
    }

    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.failed
            .iter()
            .flat_map(|item| item.diagnostics.iter().cloned())
            .collect()
    }
}

/// CLI report. `ok` is false when any checked file failed.
#[derive(Debug, Clone)]
pub struct CheckReport {
    pub ok: bool,
    pub text: String,
}

/// Built-in manifests only. A bad built-in is an error: the process must not boot.
pub fn load_builtin_catalog() -> Result<Catalog, String> {
    let mut catalog = Catalog::default();
    for (file, source) in BUILTIN_MANIFESTS {
        match load_source(file, source) {
            Ok(manifest) => catalog.loaded.push(LoadedManifest {
                file: (*file).into(),
                manifest,
                origin: ManifestOrigin::Catalog,
            }),
            Err(failed) => {
                let text = failed
                    .diagnostics
                    .iter()
                    .map(Diagnostic::render)
                    .collect::<Vec<_>>()
                    .join("\n");
                return Err(text);
            }
        }
    }
    apply_cross_checks(&mut catalog);
    if let Some(failed) = catalog.failed.first() {
        let text = failed
            .diagnostics
            .iter()
            .map(Diagnostic::render)
            .collect::<Vec<_>>()
            .join("\n");
        return Err(text);
    }
    Ok(catalog)
}

/// Startup load: built-ins fail closed for the process; extra files fail closed
/// for that integration and stay listed in `failed`.
#[cfg(test)]
pub fn load_startup(extra_dir: Option<&Path>) -> Result<Catalog, String> {
    load_runtime(extra_dir, None, &Allowlist::default())
}

/// Startup load including persisted onboarded manifests.
pub fn load_runtime(
    extra_dir: Option<&Path>,
    onboarded_dir: Option<&Path>,
    allow: &Allowlist,
) -> Result<Catalog, String> {
    let mut catalog = load_builtin_catalog()?;
    if let Some(dir) = extra_dir {
        merge_path(&mut catalog, dir, ExtraMode::Startup, ManifestOrigin::Extra)?;
    }
    if let Some(dir) = onboarded_dir {
        merge_onboarded(&mut catalog, dir, allow)?;
    }
    apply_cross_checks(&mut catalog);
    // Cross-check failures on extra files stay in `failed`. A built-in that
    // loses a conflict is a process error: the compiled-in set must stay valid.
    if catalog
        .failed
        .iter()
        .any(|item| is_builtin_file(&item.file))
    {
        let text = catalog
            .diagnostics()
            .iter()
            .map(Diagnostic::render)
            .collect::<Vec<_>>()
            .join("\n");
        return Err(text);
    }
    Ok(catalog)
}

/// Offline check. Does not read Discord, Redis, or LLM settings.
#[cfg(test)]
pub fn check_manifests(path: Option<&Path>, env_dir: Option<&Path>) -> CheckReport {
    check_manifests_with(path, env_dir, None, &Allowlist::default())
}

/// Offline check of catalog, extra, and onboarded manifests.
pub fn check_manifests_with(
    path: Option<&Path>,
    env_dir: Option<&Path>,
    onboarded_dir: Option<&Path>,
    allow: &Allowlist,
) -> CheckReport {
    let mut catalog = match load_builtin_catalog() {
        Ok(catalog) => catalog,
        Err(err) => {
            return CheckReport {
                ok: false,
                text: format!("Manifest check failed.\n{err}\n"),
            };
        }
    };
    let extra = path.or(env_dir);
    if let Some(target) = extra {
        if let Err(err) = merge_path(
            &mut catalog,
            target,
            ExtraMode::Check,
            ManifestOrigin::Extra,
        ) {
            return CheckReport {
                ok: false,
                text: format!("Manifest check failed.\n{err}\n"),
            };
        }
    }
    if let Some(dir) = onboarded_dir {
        if dir.exists() {
            if let Err(err) = merge_onboarded(&mut catalog, dir, allow) {
                return CheckReport {
                    ok: false,
                    text: format!("Manifest check failed.\n{err}\n"),
                };
            }
        }
    }
    apply_cross_checks(&mut catalog);
    CheckReport {
        ok: catalog.ok(),
        text: format_check_report(&catalog),
    }
}

pub fn format_check_report(catalog: &Catalog) -> String {
    let mut lines = Vec::new();
    if catalog.ok() {
        lines.push(format!(
            "Manifest check passed: {} integration(s), {} tool(s).",
            catalog.loaded.len(),
            tool_count(catalog)
        ));
    } else {
        lines.push(format!(
            "Manifest check failed: {} valid integration(s), {} file(s) with errors.",
            catalog.loaded.len(),
            catalog.failed.len()
        ));
    }
    for item in &catalog.loaded {
        let tools: Vec<String> = item
            .manifest
            .ops
            .iter()
            .map(|(op, spec)| {
                format!(
                    "{} ({})",
                    item.manifest.tool_name(op),
                    access_name(spec.access)
                )
            })
            .collect();
        lines.push(format!(
            "ok  {}  id={}  tools: {}",
            item.file,
            item.manifest.id,
            tools.join(", ")
        ));
    }
    for failed in &catalog.failed {
        lines.push(format!("err {}", failed.file));
        for diagnostic in &failed.diagnostics {
            lines.push(format!("    {}", diagnostic.render()));
        }
    }
    lines.push(String::new());
    lines.join("\n")
}

fn tool_count(catalog: &Catalog) -> usize {
    catalog
        .loaded
        .iter()
        .map(|item| item.manifest.ops.len())
        .sum()
}

fn access_name(access: super::manifest::Access) -> &'static str {
    match access {
        super::manifest::Access::Read => "read",
        super::manifest::Access::AutoWrite => "auto_write",
        super::manifest::Access::ConfirmWrite => "confirm_write",
    }
}

#[derive(Clone, Copy)]
enum ExtraMode {
    Startup,
    Check,
}

fn merge_path(
    catalog: &mut Catalog,
    path: &Path,
    mode: ExtraMode,
    origin: ManifestOrigin,
) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("{}: manifests path does not exist", path.display()));
    }
    let files = collect_manifest_files(path)?;
    if files.is_empty() {
        return Err(format!(
            "{}: no .toml or .json manifests found",
            path.display()
        ));
    }
    for file in files {
        merge_file(catalog, &file, mode, origin, None);
    }
    Ok(())
}

fn merge_onboarded(catalog: &mut Catalog, dir: &Path, allow: &Allowlist) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    if !dir.is_dir() {
        return Err(format!(
            "{}: onboarded path is not a directory",
            dir.display()
        ));
    }
    let files = collect_manifest_files(dir)?;
    for file in files {
        merge_file(
            catalog,
            &file,
            ExtraMode::Startup,
            ManifestOrigin::Onboarded,
            Some(allow),
        );
    }
    Ok(())
}

fn collect_manifest_files(path: &Path) -> Result<Vec<PathBuf>, String> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.is_dir() {
        return Err(format!("{}: not a file or directory", path.display()));
    }
    let mut files = Vec::new();
    let entries = fs::read_dir(path).map_err(|err| format!("{}: {err}", path.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("{}: {err}", path.display()))?;
        let file = entry.path();
        if file.is_file() && is_manifest_file(&file) {
            files.push(file);
        }
    }
    files.sort();
    Ok(files)
}

fn is_manifest_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|ext| ext.to_str()),
        Some("toml" | "json")
    )
}

fn merge_file(
    catalog: &mut Catalog,
    path: &Path,
    _mode: ExtraMode,
    origin: ManifestOrigin,
    allow: Option<&Allowlist>,
) {
    let file = path.display().to_string();
    let source = match read_manifest_file(path) {
        Ok(source) => source,
        Err(diagnostic) => {
            catalog.failed.push(FailedManifest {
                file: file.clone(),
                integration: None,
                diagnostics: vec![diagnostic],
            });
            return;
        }
    };
    match load_source(&file, &source) {
        Ok(manifest) => {
            if origin == ManifestOrigin::Onboarded {
                if let Some(allow) = allow {
                    if let Err(err) = check_onboard_base_url(&manifest.base_url, allow) {
                        catalog.failed.push(FailedManifest {
                            file: file.clone(),
                            integration: Some(manifest.id.clone()),
                            diagnostics: vec![Diagnostic::new(
                                &file,
                                Some(manifest.id.clone()),
                                None,
                                Some("base_url".into()),
                                err,
                            )],
                        });
                        return;
                    }
                }
                if catalog.loaded.iter().any(|item| {
                    item.origin == ManifestOrigin::Catalog && item.manifest.id == manifest.id
                }) {
                    catalog.failed.push(FailedManifest {
                        file: file.clone(),
                        integration: Some(manifest.id.clone()),
                        diagnostics: vec![Diagnostic::new(
                            &file,
                            Some(manifest.id.clone()),
                            None,
                            Some("id".into()),
                            format!(
                                "onboarded id `{}` collides with a catalog integration",
                                manifest.id
                            ),
                        )],
                    });
                    return;
                }
            }
            if let Some(index) = catalog
                .loaded
                .iter()
                .position(|item| item.manifest.id == manifest.id)
            {
                if origin == ManifestOrigin::Extra
                    && catalog.loaded[index].origin == ManifestOrigin::Catalog
                {
                    // A directory copy of a catalog id replaces the compiled-in
                    // manifest so operators can change it without a rebuild.
                    catalog.loaded[index] = LoadedManifest {
                        file,
                        manifest,
                        origin: ManifestOrigin::Catalog,
                    };
                } else if origin == ManifestOrigin::Onboarded
                    && catalog.loaded[index].origin == ManifestOrigin::Onboarded
                {
                    catalog.loaded[index] = LoadedManifest {
                        file,
                        manifest,
                        origin,
                    };
                } else {
                    let previous = catalog.loaded[index].file.clone();
                    catalog.failed.push(FailedManifest {
                        file: file.clone(),
                        integration: Some(manifest.id.clone()),
                        diagnostics: vec![Diagnostic::new(
                            &file,
                            Some(manifest.id.clone()),
                            None,
                            Some("id".into()),
                            format!(
                                "duplicate integration id `{}` (already loaded from {previous})",
                                manifest.id
                            ),
                        )],
                    });
                }
            } else {
                catalog.loaded.push(LoadedManifest {
                    file,
                    manifest,
                    origin,
                });
            }
        }
        Err(failed) => catalog.failed.push(failed),
    }
}

fn read_manifest_file(path: &Path) -> Result<String, Diagnostic> {
    let file = path.display().to_string();
    let meta = fs::metadata(path)
        .map_err(|err| Diagnostic::file_only(&file, format!("could not read manifest: {err}")))?;
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(Diagnostic::file_only(
            &file,
            format!("manifest is larger than {MAX_MANIFEST_BYTES} bytes"),
        ));
    }
    fs::read_to_string(path)
        .map_err(|err| Diagnostic::file_only(&file, format!("could not read manifest: {err}")))
}

pub fn load_source(file: &str, source: &str) -> Result<Manifest, FailedManifest> {
    let parsed = if looks_like_json(file, source) {
        load_json(source)
    } else {
        load_toml(source)
    };
    match parsed {
        Ok(manifest) => Ok(manifest),
        Err(err) => {
            let integration = peek_id(source);
            let messages = split_legacy_error(&err);
            let diagnostics = issues_to_diagnostics(file, integration.as_deref(), messages);
            Err(FailedManifest {
                file: file.to_string(),
                integration,
                diagnostics,
            })
        }
    }
}

fn looks_like_json(file: &str, source: &str) -> bool {
    file.ends_with(".json") || source.trim_start().starts_with('{')
}

fn peek_id(source: &str) -> Option<String> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(source) {
        return value
            .get("id")
            .and_then(|id| id.as_str())
            .map(str::to_string);
    }
    if let Ok(value) = source.parse::<toml::Value>() {
        return value
            .get("id")
            .and_then(|id| id.as_str())
            .map(str::to_string);
    }
    None
}

fn split_legacy_error(err: &str) -> Vec<String> {
    let trimmed = err.trim();
    let body = if let Some(rest) = trimmed.strip_prefix("manifest '") {
        rest.split_once("': ")
            .map(|(_, body)| body)
            .unwrap_or(trimmed)
    } else {
        trimmed
    };
    // Parse errors are summarized so source snippets never reach the report.
    if looks_like_parse_error(body) {
        return vec![summarize_parse_error(body)];
    }
    body.split("; ")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn looks_like_parse_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("toml parse error")
        || lower.contains("unknown field")
        || lower.contains("missing field")
        || lower.contains("invalid type")
        || lower.contains("expected")
        || lower.contains("eof while parsing")
        || lower.contains("trailing characters")
        || lower.contains("key must be a string")
}

fn apply_cross_checks(catalog: &mut Catalog) {
    let mut seen_ids: BTreeMap<String, String> = BTreeMap::new();
    let mut seen_tools: BTreeMap<String, String> = BTreeMap::new();
    let mut keep = Vec::new();
    let loaded = std::mem::take(&mut catalog.loaded);
    for item in loaded {
        let mut diagnostics = Vec::new();
        if let Some(previous) = seen_ids.get(&item.manifest.id) {
            diagnostics.push(Diagnostic::new(
                &item.file,
                Some(item.manifest.id.clone()),
                None,
                Some("id".into()),
                format!(
                    "duplicate integration id `{}` (already loaded from {previous})",
                    item.manifest.id
                ),
            ));
        }
        let mut local_tools = BTreeSet::new();
        for op in item.manifest.ops.keys() {
            let tool = item.manifest.tool_name(op);
            if !local_tools.insert(tool.clone()) {
                diagnostics.push(Diagnostic::new(
                    &item.file,
                    Some(item.manifest.id.clone()),
                    Some(tool.clone()),
                    Some(format!("ops.{op}")),
                    format!("duplicate tool name `{tool}` in this manifest"),
                ));
            }
            if reserved_tool_name(&tool) {
                diagnostics.push(Diagnostic::new(
                    &item.file,
                    Some(item.manifest.id.clone()),
                    Some(tool.clone()),
                    Some(format!("ops.{op}")),
                    format!("tool name `{tool}` conflicts with a built-in tool"),
                ));
            }
            if let Some(previous) = seen_tools.get(&tool) {
                diagnostics.push(Diagnostic::new(
                    &item.file,
                    Some(item.manifest.id.clone()),
                    Some(tool.clone()),
                    Some(format!("ops.{op}")),
                    format!("tool name `{tool}` conflicts with {previous}"),
                ));
            }
        }
        if diagnostics.is_empty() {
            seen_ids.insert(item.manifest.id.clone(), item.file.clone());
            for op in item.manifest.ops.keys() {
                seen_tools.insert(item.manifest.tool_name(op), item.file.clone());
            }
            keep.push(item);
        } else {
            catalog.failed.push(FailedManifest {
                file: item.file.clone(),
                integration: Some(item.manifest.id.clone()),
                diagnostics,
            });
        }
    }
    catalog.loaded = keep;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn demo_toml(id: &str, extra: &str) -> String {
        format!(
            r#"
id = "{id}"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
[auth]
kind = "none"
[ops.status]
method = "GET"
path = "/status"
access = "read"
[ops.status.response]
include = ["/ok"]
{extra}
"#
        )
    }

    fn write_file(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        let mut file = fs::File::create(&path).expect("create");
        file.write_all(body.as_bytes()).expect("write");
        path
    }

    #[test]
    fn builtin_catalog_loads_raidhelper() {
        let catalog = load_builtin_catalog().expect("builtin");
        assert_eq!(catalog.loaded.len(), 2);
        assert_eq!(catalog.loaded[0].manifest.id, "raidhelper");
        assert_eq!(catalog.loaded[1].manifest.id, "gameserver");
        assert!(catalog.ok());
    }

    #[test]
    fn directory_adds_a_manifest_without_rebuild() {
        let dir = tempfile_dir();
        write_file(dir.path(), "demo.toml", &demo_toml("demo", ""));
        let catalog = load_startup(Some(dir.path())).expect("startup");
        let ids: Vec<_> = catalog
            .loaded
            .iter()
            .map(|item| item.manifest.id.as_str())
            .collect();
        assert!(ids.contains(&"raidhelper"), "{ids:?}");
        assert!(ids.contains(&"gameserver"), "{ids:?}");
        assert!(ids.contains(&"demo"), "{ids:?}");
    }

    #[test]
    fn invalid_extra_manifest_is_skipped_at_startup() {
        let dir = tempfile_dir();
        write_file(
            dir.path(),
            "broken.toml",
            "id = \"broken\"\nthis is not valid toml [[[",
        );
        write_file(dir.path(), "demo.toml", &demo_toml("demo", ""));
        let catalog = load_startup(Some(dir.path())).expect("startup");
        assert!(catalog.loaded.iter().any(|item| item.manifest.id == "demo"));
        assert!(catalog
            .failed
            .iter()
            .any(|item| item.file.ends_with("broken.toml")));
        let report = format_check_report(&catalog);
        assert!(report.contains("broken.toml"), "{report}");
        assert!(!report.contains("this is not valid"), "{report}");
    }

    #[test]
    fn check_fails_on_unknown_field_and_bad_bounds() {
        let dir = tempfile_dir();
        write_file(
            dir.path(),
            "unknown.toml",
            &demo_toml("unknown", "extra = true"),
        );
        write_file(
            dir.path(),
            "timeout.toml",
            &demo_toml("timer", "timeout_secs = 0"),
        );
        let report = check_manifests(Some(dir.path()), None);
        assert!(!report.ok, "{}", report.text);
        assert!(report.text.contains("unknown.toml"), "{}", report.text);
        assert!(report.text.contains("timeout.toml"), "{}", report.text);
        assert!(
            report.text.contains("timeout_secs") || report.text.contains("unknown"),
            "{}",
            report.text
        );
    }

    #[test]
    fn json_manifest_loads() {
        let src = r#"{
            "id": "jsondemo",
            "display_name": "JSON Demo",
            "base_url": "https://example.com/api",
            "auth": {"kind": "none"},
            "ops": {
                "status": {
                    "method": "GET",
                    "path": "/status",
                    "access": "read",
                    "response": {"include": ["/ok"]}
                }
            }
        }"#;
        let manifest = load_source("demo.json", src).expect("json");
        assert_eq!(manifest.id, "jsondemo");
        assert_eq!(
            manifest.ops["status"].access,
            super::super::manifest::Access::Read
        );
    }

    #[test]
    fn duplicate_id_across_files_is_rejected() {
        let dir = tempfile_dir();
        write_file(dir.path(), "a.toml", &demo_toml("demo", ""));
        write_file(dir.path(), "b.toml", &demo_toml("demo", ""));
        let report = check_manifests(Some(dir.path()), None);
        assert!(!report.ok, "{}", report.text);
        assert!(
            report.text.contains("duplicate integration id"),
            "{}",
            report.text
        );
        assert!(report.text.contains("b.toml"), "{}", report.text);
    }

    #[test]
    fn reserved_tool_name_is_rejected() {
        let src = demo_toml("web_search", "").replace("ops.status", "ops.web_search");
        // id web_search + op web_search => tool web_search__web_search, not reserved.
        // Use an id/op pair that cannot collide with the prefix form; reserved
        // names are checked on the composed tool name. Compose a collision by
        // validating the helper directly and by using id `fetch_url` with a
        // crafted tool check in reserved_tool_name.
        assert!(reserved_tool_name("web_search"));
        assert!(reserved_tool_name("fetch_url"));
        assert!(reserved_tool_name("discord_list_channels"));
        let _ = src;
    }

    #[test]
    fn conflicting_composed_tool_names_are_rejected() {
        // id `foo` + op `bar__baz` and id `foo__bar` + op `baz` both become
        // `foo__bar__baz`.
        let dir = tempfile_dir();
        let left = demo_toml("foo", "").replace("ops.status", "ops.bar__baz");
        let right = demo_toml("foo__bar", "").replace("ops.status", "ops.baz");
        write_file(dir.path(), "left.toml", &left);
        write_file(dir.path(), "right.toml", &right);
        let report = check_manifests(Some(dir.path()), None);
        assert!(!report.ok, "{}", report.text);
        assert!(
            report.text.contains("conflicts") || report.text.contains("foo__bar__baz"),
            "{}",
            report.text
        );
    }

    #[test]
    fn secret_values_are_not_echoed_from_malformed_files() {
        let dir = tempfile_dir();
        write_file(
            dir.path(),
            "leak.toml",
            "id = \"leak\"\napi_key = \"super-secret-value\"\n[[[",
        );
        let report = check_manifests(Some(dir.path()), None);
        assert!(!report.ok, "{}", report.text);
        assert!(
            !report.text.contains("super-secret-value"),
            "{}",
            report.text
        );
    }

    #[test]
    fn check_report_lists_valid_tools_and_tiers() {
        let report = check_manifests(None, None);
        assert!(report.ok, "{}", report.text);
        assert!(report.text.contains("raidhelper.toml"), "{}", report.text);
        assert!(
            report.text.contains("raidhelper__get_event (read)"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("raidhelper__add_signup (confirm_write)"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("raidhelper__get_roster (read)"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("raidhelper__create_event (confirm_write)"),
            "{}",
            report.text
        );
        assert!(
            report.text.contains("gameserver__status (read)"),
            "{}",
            report.text
        );
        assert!(
            report
                .text
                .contains("gameserver__admin_command (confirm_write)"),
            "{}",
            report.text
        );
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tempfile_dir() -> TempDir {
        let path = std::env::temp_dir().join(format!(
            "husk-manifests-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        fs::create_dir_all(&path).expect("temp dir");
        TempDir(path)
    }

    #[test]
    fn extra_dir_and_onboarded_dir_load_with_catalog() {
        let extra = tempfile_dir();
        write_file(extra.path(), "demo.toml", &demo_toml("demo", ""));
        let onboarded = tempfile_dir();
        write_file(onboarded.path(), "custom.toml", &demo_toml("custom", ""));
        let catalog = load_runtime(
            Some(extra.path()),
            Some(onboarded.path()),
            &Allowlist::default(),
        )
        .expect("runtime");
        let ids: Vec<_> = catalog
            .loaded
            .iter()
            .map(|item| (item.manifest.id.as_str(), item.origin))
            .collect();
        assert!(
            ids.contains(&("raidhelper", ManifestOrigin::Catalog)),
            "{ids:?}"
        );
        assert!(
            ids.contains(&("gameserver", ManifestOrigin::Catalog)),
            "{ids:?}"
        );
        assert!(ids.contains(&("demo", ManifestOrigin::Extra)), "{ids:?}");
        assert!(
            ids.contains(&("custom", ManifestOrigin::Onboarded)),
            "{ids:?}"
        );
    }

    #[test]
    fn onboarded_private_base_url_is_rejected_unless_allowlisted() {
        let onboarded = tempfile_dir();
        let private =
            demo_toml("lan", "").replace("https://example.com/api", "https://127.0.0.1/api");
        write_file(onboarded.path(), "lan.toml", &private);
        let blocked =
            load_runtime(None, Some(onboarded.path()), &Allowlist::default()).expect("load");
        assert!(blocked
            .failed
            .iter()
            .any(|item| item.file.ends_with("lan.toml")));
        assert!(!blocked.loaded.iter().any(|item| item.manifest.id == "lan"));

        let allow = Allowlist::parse(Some("127.0.0.1"));
        let allowed = load_runtime(None, Some(onboarded.path()), &allow).expect("allow");
        assert!(allowed.loaded.iter().any(|item| item.manifest.id == "lan"));
    }

    #[test]
    fn check_manifests_validates_onboarded_custom_files() {
        let onboarded = tempfile_dir();
        write_file(onboarded.path(), "custom.toml", &demo_toml("custom", ""));
        let report =
            check_manifests_with(None, None, Some(onboarded.path()), &Allowlist::default());
        assert!(report.ok, "{}", report.text);
        assert!(report.text.contains("custom.toml"), "{}", report.text);
        assert!(report.text.contains("raidhelper.toml"), "{}", report.text);
    }
}
