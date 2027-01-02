//! Startup checks. A bad built-in manifest refuses to boot.

use regex::Regex;
use std::collections::BTreeSet;
use url::Url;

use super::manifest::*;
use super::project::{template_pointers, validate_pointer};
use crate::perms::parse_permission_name;

pub fn validate_manifest(manifest: &Manifest) -> Result<(), String> {
    let mut errors = Vec::new();
    let id_re = Regex::new(r"^[a-z0-9_]{1,32}$").map_err(|err| format!("id regex: {err}"))?;
    let tool_re =
        Regex::new(r"^[A-Za-z0-9_-]{1,64}$").map_err(|err| format!("tool regex: {err}"))?;

    if !id_re.is_match(&manifest.id) {
        errors.push(format!(
            "id '{}' must match {}",
            manifest.id, "^[a-z0-9_]{1,32}$"
        ));
    }
    if manifest.display_name.trim().is_empty() {
        errors.push("display_name is empty".into());
    }
    if let Some(description) = &manifest.description {
        if description.trim().is_empty() {
            errors.push("description is empty".into());
        } else if description.chars().count() > 240 {
            errors.push("description is too long".into());
        }
    }
    if manifest.response_max_bytes == 0 || manifest.response_max_bytes > 1_048_576 {
        errors.push("response_max_bytes must be between 1 and 1048576".into());
    }
    if !valid_timeout_secs(manifest.timeout_secs) {
        errors.push(format!(
            "timeout_secs must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"
        ));
    }
    if !valid_output_cap(manifest.output_max_bytes) {
        errors.push(format!(
            "output_max_bytes must be between 1 and {MAX_OUTPUT_MAX_BYTES}"
        ));
    }
    if let Err(e) = validate_base_url(&manifest.base_url, manifest.allow_http) {
        errors.push(e);
    }
    errors.extend(validate_secret_and_config_env(manifest));
    if let Err(e) = validate_auth(manifest) {
        errors.push(e);
    }

    if manifest.ops.is_empty() {
        errors.push("manifest has no ops".into());
    }
    for (name, op) in &manifest.ops {
        if !id_re.is_match(name) {
            errors.push(format!("op '{name}' must match ^[a-z0-9_]{{1,32}}$"));
        }
        let tool = manifest.tool_name(name);
        if !tool_re.is_match(&tool) {
            errors.push(format!("tool name '{tool}' is not a valid function name"));
        }
        if reserved_tool_name(&tool) {
            errors.push(format!("tool '{tool}' conflicts with a built-in tool name"));
        }
        errors.extend(validate_op(manifest, name, op));
    }
    if let Some(inbound) = &manifest.inbound {
        errors.extend(validate_inbound(manifest, inbound));
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("manifest '{}': {}", manifest.id, errors.join("; ")))
    }
}

pub fn validate_base_url(raw: &str, allow_http: bool) -> Result<(), String> {
    let url = Url::parse(raw).map_err(|e| format!("base_url: {e}"))?;
    let scheme_ok = url.scheme() == "https" || (allow_http && url.scheme() == "http");
    if !scheme_ok {
        return Err(if allow_http {
            "base_url must be http or https".into()
        } else {
            "base_url must be https".into()
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("base_url must not contain userinfo".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("base_url must not contain a query or fragment".into());
    }
    if url.host_str().unwrap_or("").is_empty() {
        return Err("base_url has no host".into());
    }
    if raw.contains('{') {
        return Err("base_url must not contain placeholders".into());
    }
    Ok(())
}

fn valid_husk_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('H'))
        && name.starts_with("HUSK_")
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn validate_secret_and_config_env(manifest: &Manifest) -> Vec<String> {
    let mut errors = Vec::new();
    for (name, decl) in &manifest.secrets {
        if let Some(env) = &decl.env {
            if !valid_husk_env_name(env) {
                errors.push(format!(
                    "secret '{name}' env must be a HUSK_ environment variable name"
                ));
            }
        }
    }
    for (name, decl) in &manifest.config {
        if let Some(env) = &decl.env {
            if !valid_husk_env_name(env) {
                errors.push(format!(
                    "config '{name}' env must be a HUSK_ environment variable name"
                ));
            }
        }
        if decl.default_from.is_some() && decl.env.is_some() {
            errors.push(format!(
                "config '{name}' cannot set both default_from and env"
            ));
        }
    }
    errors
}

/// Read a `HUSK_*` variable. Empty values are treated as unset.
pub fn env_value(name: &str) -> Option<String> {
    if !valid_husk_env_name(name) {
        return None;
    }
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn validate_auth(manifest: &Manifest) -> Result<(), String> {
    match manifest.auth.kind {
        AuthKind::None => {
            if manifest.auth.header.is_some() || manifest.auth.secret.is_some() {
                return Err("auth kind none does not take header or secret".into());
            }
        }
        AuthKind::Header => {
            let header = manifest.auth.header.as_deref().unwrap_or("");
            if !valid_header_name(header) {
                return Err("auth header name is missing or unsafe".into());
            }
            require_secret(manifest, manifest.auth.secret.as_deref())?;
        }
        AuthKind::Bearer => {
            if manifest.auth.header.is_some() {
                return Err("auth kind bearer does not take a header name".into());
            }
            require_secret(manifest, manifest.auth.secret.as_deref())?;
        }
    }
    Ok(())
}

fn require_secret(manifest: &Manifest, name: Option<&str>) -> Result<(), String> {
    let Some(name) = name.filter(|s| !s.is_empty()) else {
        return Err("auth secret name is missing".into());
    };
    if !manifest.secrets.contains_key(name) {
        return Err(format!("secret '{name}' is not declared"));
    }
    Ok(())
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Resolve declared access into the 3-tier enum. Fail closed: omitted or
/// legacy writes never become AutoWrite.
pub fn normalize_manifest(manifest: &mut Manifest) -> Result<(), String> {
    let mut errors = Vec::new();
    for (name, op) in &mut manifest.ops {
        match resolve_access(name, op) {
            Ok(access) => {
                op.access = access;
                op.confirm = access.needs_confirm();
            }
            Err(err) => errors.push(err),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("manifest '{}': {}", manifest.id, errors.join("; ")))
    }
}

fn resolve_access(name: &str, op: &Op) -> Result<Access, String> {
    match op.declared_access {
        Some(DeclaredAccess::Read) => {
            if op.confirm {
                Err(format!(
                    "op '{name}' is read-only and cannot require confirm"
                ))
            } else {
                Ok(Access::Read)
            }
        }
        Some(DeclaredAccess::AutoWrite) => {
            if op.confirm {
                Err(format!(
                    "op '{name}' is auto_write and cannot set confirm = true"
                ))
            } else {
                Ok(Access::AutoWrite)
            }
        }
        Some(DeclaredAccess::ConfirmWrite) => Ok(Access::ConfirmWrite),
        Some(DeclaredAccess::WriteSelf | DeclaredAccess::WriteOthers | DeclaredAccess::Admin) => {
            if op.confirm {
                Ok(Access::ConfirmWrite)
            } else {
                Err(format!(
                    "op '{name}' is a write and must set confirm = true"
                ))
            }
        }
        None => {
            if op.confirm {
                Ok(Access::ConfirmWrite)
            } else if op.method == Method::Get {
                Ok(Access::Read)
            } else {
                // Omitted access on a write never grants AutoWrite.
                Ok(Access::ConfirmWrite)
            }
        }
    }
}

fn validate_op(manifest: &Manifest, name: &str, op: &Op) -> Vec<String> {
    let mut errors = Vec::new();
    if op.access.needs_confirm() != op.confirm {
        errors.push(format!(
            "op '{name}' confirm flag does not match its access tier"
        ));
    }
    errors.extend(validate_preview(name, op));
    let placeholders = path_placeholders(&op.path);
    let mut path_params = BTreeSet::new();
    for (pname, param) in &op.params {
        if !valid_param_name(pname) {
            errors.push(format!("op '{name}' param '{pname}' has an invalid name"));
        }
        match param.source {
            SourceKind::Config => match &param.key {
                Some(key) if manifest.config.contains_key(key) => {}
                Some(key) => errors.push(format!(
                    "op '{name}' param '{pname}' references undeclared config '{key}'"
                )),
                None => errors.push(format!(
                    "op '{name}' param '{pname}' source config needs key"
                )),
            },
            SourceKind::Const => {
                if param.value.is_none() {
                    errors.push(format!(
                        "op '{name}' param '{pname}' source const needs value"
                    ));
                }
            }
            SourceKind::Model | SourceKind::Invoker | SourceKind::Guild => {
                if param.key.is_some() || param.value.is_some() {
                    errors.push(format!(
                        "op '{name}' param '{pname}' must not set key or value"
                    ));
                }
            }
        }
        if param.default_from.is_some() {
            if param.source != SourceKind::Model {
                errors.push(format!(
                    "op '{name}' param '{pname}' default_from is only valid on model params"
                ));
            }
            if param.required != Some(false) {
                errors.push(format!(
                    "op '{name}' param '{pname}' default_from needs required = false"
                ));
            }
        }
        if param.location == ParamIn::Path
            && param.source == SourceKind::Model
            && !param.model_required()
            && param.default_from.is_none()
        {
            errors.push(format!(
                "op '{name}' optional path param '{pname}' needs default_from"
            ));
        }
        if param.location == ParamIn::Path {
            path_params.insert(pname.clone());
            if param.pattern.is_none() {
                errors.push(format!("op '{name}' path param '{pname}' needs a pattern"));
            }
            if param.ty != ParamType::String {
                errors.push(format!("op '{name}' path param '{pname}' must be a string"));
            }
        }
        if let Some(pattern) = &param.pattern {
            if Regex::new(pattern).is_err() {
                errors.push(format!(
                    "op '{name}' param '{pname}' has an invalid pattern"
                ));
            }
        }
        if param.max_length.is_some() && param.ty != ParamType::String {
            errors.push(format!(
                "op '{name}' param '{pname}' max_length is only for strings"
            ));
        }
        if param.enum_values.is_some() && param.ty != ParamType::String {
            errors.push(format!(
                "op '{name}' param '{pname}' enum is only for strings"
            ));
        }
        if !param.is_model() && param.description.is_some() {
            // Descriptions on hidden params would be unused. Allow them; they are docs.
        }
    }
    for placeholder in &placeholders {
        if !path_params.contains(placeholder) {
            errors.push(format!(
                "op '{name}' path placeholder '{{{placeholder}}}' has no path param"
            ));
        }
    }
    for pname in &path_params {
        if !placeholders.contains(pname) {
            errors.push(format!(
                "op '{name}' path param '{pname}' is not in the path"
            ));
        }
    }
    if op.path.contains('?') || op.path.contains('#') || op.path.contains("..") {
        errors.push(format!("op '{name}' path is not a fixed template"));
    }
    if !op.path.starts_with('/') {
        errors.push(format!("op '{name}' path must start with /"));
    }

    if let Some(requires) = &op.requires {
        for perm in requires {
            if parse_permission_name(perm).is_none() {
                errors.push(format!("op '{name}' has unknown permission '{perm}'"));
            }
        }
    }

    for guard in &op.guards {
        errors.extend(validate_guard(manifest, name, op, guard));
    }
    for pointer in &op.response.include {
        if validate_pointer(pointer).is_err() {
            errors.push(format!(
                "op '{name}' response pointer '{pointer}' is invalid"
            ));
        }
    }
    if let Some(pre) = &op.preflight {
        match manifest.ops.get(pre) {
            None => errors.push(format!("op '{name}' preflight '{pre}' does not exist")),
            Some(pre_op) => {
                if pre_op.access != Access::Read || pre_op.confirm {
                    errors.push(format!("op '{name}' preflight '{pre}' must be a read op"));
                }
                if pre_op.preflight.is_some() {
                    errors.push(format!("op '{name}' preflight '{pre}' must not chain"));
                }
                for (pname, param) in &pre_op.params {
                    if param.source == SourceKind::Model && !op.params.contains_key(pname) {
                        errors.push(format!(
                            "op '{name}' preflight '{pre}' needs model param '{pname}'"
                        ));
                    }
                }
            }
        }
    } else if op.method != Method::Get && guards_need_response(&op.guards) {
        errors.push(format!("op '{name}' response guards need a preflight read"));
    }
    if op.auth == Some(true) && manifest.auth.kind == AuthKind::None {
        errors.push(format!(
            "op '{name}' requires auth but the manifest has none"
        ));
    }
    if let Some(cap) = op.response_max_bytes {
        if cap == 0 || cap > 1_048_576 {
            errors.push(format!(
                "op '{name}' response_max_bytes must be between 1 and 1048576"
            ));
        }
    }
    if let Some(secs) = op.timeout_secs {
        if !valid_timeout_secs(secs) {
            errors.push(format!(
                "op '{name}' timeout_secs must be between {MIN_TIMEOUT_SECS} and {MAX_TIMEOUT_SECS}"
            ));
        }
    }
    if let Some(cap) = op.output_max_bytes {
        if !valid_output_cap(cap) {
            errors.push(format!(
                "op '{name}' output_max_bytes must be between 1 and {MAX_OUTPUT_MAX_BYTES}"
            ));
        }
    }
    errors
}

fn valid_timeout_secs(secs: u64) -> bool {
    (MIN_TIMEOUT_SECS..=MAX_TIMEOUT_SECS).contains(&secs)
}

fn valid_output_cap(cap: usize) -> bool {
    cap > 0 && cap <= MAX_OUTPUT_MAX_BYTES
}

fn guards_need_response(guards: &[Guard]) -> bool {
    guards.iter().any(|guard| match guard {
        Guard::ResponseFieldEquals { .. } | Guard::ArrayItemFieldEquals { .. } => true,
        Guard::InvokerCanView { pointer, .. } => pointer.is_some(),
    })
}

fn validate_guard(manifest: &Manifest, op_name: &str, op: &Op, guard: &Guard) -> Vec<String> {
    let mut errors = Vec::new();
    let pointers: Vec<&str> = match guard {
        Guard::ResponseFieldEquals { pointer, equals } => {
            errors.extend(validate_value_ref(manifest, op_name, equals));
            vec![pointer.as_str()]
        }
        Guard::InvokerCanView { pointer, param, .. } => {
            match (pointer.as_deref(), param.as_deref()) {
                (Some(pointer), None) => vec![pointer],
                (None, Some(name)) => {
                    if !op.params.contains_key(name) {
                        errors.push(format!(
                            "op '{op_name}' guard param '{name}' is not a param"
                        ));
                    }
                    vec![]
                }
                _ => {
                    errors.push(format!(
                        "op '{op_name}' invoker_can_view must set exactly one of pointer or param"
                    ));
                    vec![]
                }
            }
        }
        Guard::ArrayItemFieldEquals {
            array_pointer,
            match_pointer,
            match_param,
            field_pointer,
            equals,
        } => {
            errors.extend(validate_value_ref(manifest, op_name, equals));
            if !op.params.contains_key(match_param) {
                errors.push(format!(
                    "op '{op_name}' array guard match_param '{match_param}' is not a param"
                ));
            }
            vec![
                array_pointer.as_str(),
                match_pointer.as_str(),
                field_pointer.as_str(),
            ]
        }
    };
    for pointer in pointers {
        if validate_pointer(pointer).is_err() || pointer.contains('*') {
            errors.push(format!(
                "op '{op_name}' guard pointer '{pointer}' is invalid"
            ));
        }
    }
    errors
}

fn validate_value_ref(manifest: &Manifest, op_name: &str, value: &ValueRef) -> Vec<String> {
    let mut set = 0;
    if value.config.is_some() {
        set += 1;
    }
    if value.guild {
        set += 1;
    }
    if value.invoker {
        set += 1;
    }
    let mut errors = Vec::new();
    if set != 1 {
        errors.push(format!(
            "op '{op_name}' guard equals must set exactly one of config, guild, invoker"
        ));
    }
    if let Some(key) = &value.config {
        if !manifest.config.contains_key(key) {
            errors.push(format!(
                "op '{op_name}' guard references undeclared config '{key}'"
            ));
        }
    }
    errors
}

fn validate_inbound(manifest: &Manifest, inbound: &Inbound) -> Vec<String> {
    let mut errors = Vec::new();
    if !valid_header_name(&inbound.header) {
        errors.push("inbound header name is missing or unsafe".into());
    }
    if let Some(header) = &inbound.timestamp_header {
        if !valid_header_name(header) {
            errors.push("inbound timestamp_header is missing or unsafe".into());
        }
    }
    if let Some(header) = &inbound.delivery_id_header {
        if !valid_header_name(header) {
            errors.push("inbound delivery_id_header is missing or unsafe".into());
        }
    }
    if !manifest.secrets.contains_key(&inbound.secret) {
        errors.push(format!(
            "inbound secret '{}' is not declared",
            inbound.secret
        ));
    }
    if inbound.max_body_bytes == 0 || inbound.max_body_bytes > 1_048_576 {
        errors.push("inbound max_body_bytes must be between 1 and 1048576".into());
    }
    if !inbound.event_pointer.is_empty() && validate_pointer(&inbound.event_pointer).is_err() {
        errors.push("inbound event_pointer is invalid".into());
    }
    if inbound.events.is_empty() {
        errors.push("inbound has no events".into());
    }
    for (name, event) in &inbound.events {
        if name.is_empty() || name.len() > 64 || name.chars().any(|c| c.is_whitespace()) {
            errors.push(format!("inbound event '{name}' has an invalid name"));
        }
        if event.template.trim().is_empty() {
            errors.push(format!("inbound event '{name}' has an empty template"));
        }
        for pointer in &event.include {
            if validate_pointer(pointer).is_err() {
                errors.push(format!(
                    "inbound event '{name}' include pointer '{pointer}' is invalid"
                ));
            }
        }
        for pointer in template_pointers(&event.template) {
            if !event.include.iter().any(|p| p == &pointer) {
                errors.push(format!(
                    "inbound event '{name}' template uses '{pointer}' which is not allowlisted"
                ));
            }
        }
        if let Some(check) = &event.guild_check {
            if validate_pointer(&check.pointer).is_err() || check.pointer.contains('*') {
                errors.push(format!(
                    "inbound event '{name}' guild_check pointer is invalid"
                ));
            }
            errors.extend(validate_value_ref_inbound(manifest, name, &check.equals));
        }
    }
    errors
}

fn validate_value_ref_inbound(manifest: &Manifest, event: &str, value: &ValueRef) -> Vec<String> {
    let mut errors = validate_value_ref_count(value);
    if let Some(key) = &value.config {
        if !manifest.config.contains_key(key) {
            errors.push(format!(
                "inbound event '{event}' references undeclared config '{key}'"
            ));
        }
    }
    errors
}

fn validate_value_ref_count(value: &ValueRef) -> Vec<String> {
    let set = u8::from(value.config.is_some()) + u8::from(value.guild) + u8::from(value.invoker);
    if set == 1 {
        Vec::new()
    } else {
        vec!["a value ref must set exactly one of config, guild, invoker".into()]
    }
}

fn path_placeholders(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('}') else {
            out.push(rest.to_string());
            break;
        };
        out.push(rest[..end].to_string());
        rest = &rest[end + 1..];
    }
    out
}

fn valid_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_') && name.len() <= 64
}

pub fn load_toml(source: &str) -> Result<Manifest, String> {
    let mut manifest: Manifest = toml::from_str(source)
        .map_err(|e| super::diagnostic::summarize_parse_error(&e.to_string()))?;
    normalize_manifest(&mut manifest)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

pub fn load_json(source: &str) -> Result<Manifest, String> {
    let mut manifest: Manifest = serde_json::from_str(source)
        .map_err(|e| super::diagnostic::summarize_parse_error(&e.to_string()))?;
    normalize_manifest(&mut manifest)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Names the model already uses for built-in tools. A manifest tool must not
/// reuse one of these, and must not start with `discord_`.
pub fn reserved_tool_name(name: &str) -> bool {
    matches!(name, "web_search" | "fetch_url")
        || name.starts_with("discord_")
        || crate::discord_admin::is_admin_tool_name(name)
}

#[cfg(test)]
pub fn load_builtin() -> Result<Vec<Manifest>, String> {
    let sources = [
        (
            "raidhelper.toml",
            include_str!("../../manifests/raidhelper.toml"),
        ),
        (
            "gameserver.toml",
            include_str!("../../manifests/gameserver.toml"),
        ),
    ];
    let mut out = Vec::new();
    for (name, source) in sources {
        out.push(load_toml(source).map_err(|e| format!("{name}: {e}"))?);
    }
    Ok(out)
}

#[cfg(test)]
pub fn load_builtin_id(id: &str) -> Manifest {
    load_builtin()
        .expect("built-in manifests")
        .into_iter()
        .find(|manifest| manifest.id == id)
        .unwrap_or_else(|| panic!("missing built-in {id}"))
}

/// Permissions an op requires. Missing `requires` uses a fail-closed default.
pub fn required_names(op: &Op) -> Vec<String> {
    if let Some(names) = &op.requires {
        return names.clone();
    }
    match op.access {
        Access::Read => vec!["VIEW_CHANNEL".into()],
        Access::AutoWrite => vec!["VIEW_CHANNEL".into(), "SEND_MESSAGES".into()],
        // Confirm-gated writes default to Manage Server when `requires` is omitted.
        Access::ConfirmWrite => vec!["MANAGE_GUILD".into()],
    }
}

fn validate_preview(name: &str, op: &Op) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(preview) = &op.preview else {
        return errors;
    };
    if !op.access.needs_confirm() {
        errors.push(format!(
            "op '{name}' preview is only valid on confirm_write"
        ));
    }
    if preview.trim().is_empty() {
        errors.push(format!("op '{name}' preview is empty"));
    }
    if preview.chars().count() > 500 {
        errors.push(format!("op '{name}' preview is too long"));
    }
    for placeholder in super::project::preview_placeholders(preview) {
        if !op.params.contains_key(&placeholder) {
            errors.push(format!(
                "op '{name}' preview uses '{{{placeholder}}}' which is not a param"
            ));
        }
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_raidhelper_loads() {
        let manifests = load_builtin().expect("built-in manifests");
        assert_eq!(manifests.len(), 2);
        assert_eq!(manifests[0].id, "raidhelper");
        assert!(manifests[0].ops.contains_key("get_event"));
        assert!(manifests[0].ops.contains_key("get_roster"));
        assert!(manifests[0].ops.contains_key("list_events"));
        assert!(manifests[0].ops.contains_key("add_signup"));
        assert!(manifests[0].ops.contains_key("create_event"));
        assert_eq!(manifests[1].id, "gameserver");
        assert_eq!(manifests[1].ops["status"].access, Access::Read);
        assert_eq!(manifests[1].ops["tps"].access, Access::Read);
        assert_eq!(manifests[1].ops["players"].access, Access::Read);
        assert_eq!(manifests[1].ops["whitelist"].access, Access::ConfirmWrite);
        assert_eq!(
            manifests[1].ops["admin_command"].access,
            Access::ConfirmWrite
        );
    }

    #[test]
    fn malformed_json_fails_without_echoing_values() {
        let err = load_json(r#"{"id":"demo","api_key":"super-secret-value""#).unwrap_err();
        assert!(!err.contains("super-secret-value"), "{err}");
    }

    #[test]
    fn unknown_field_fails() {
        let mut src = include_str!("../../manifests/raidhelper.toml").to_string();
        src.push_str("\nextra = true\n");
        let err = load_toml(&src).unwrap_err();
        assert!(err.to_lowercase().contains("unknown") || err.contains("extra"));
    }

    #[test]
    fn undeclared_placeholder_fails() {
        let src = r#"
id = "demo"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
[auth]
kind = "none"
[ops.get]
method = "GET"
path = "/things/{thing_id}"
access = "read"
requires = ["VIEW_CHANNEL"]
[ops.get.response]
include = ["/id"]
"#;
        let err = load_toml(src).unwrap_err();
        assert!(err.contains("thing_id"), "{err}");
    }

    #[test]
    fn bad_pointer_fails() {
        let src = r#"
id = "demo"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
[auth]
kind = "none"
[ops.get]
method = "GET"
path = "/things"
access = "read"
requires = ["VIEW_CHANNEL"]
[ops.get.response]
include = ["title"]
"#;
        let err = load_toml(src).unwrap_err();
        assert!(err.contains("pointer") || err.contains("title"), "{err}");
    }

    #[test]
    fn http_base_url_fails() {
        let src = r#"
id = "demo"
display_name = "Demo"
base_url = "http://example.com/api"
response_max_bytes = 1024
[auth]
kind = "none"
[ops.get]
method = "GET"
path = "/things"
access = "read"
requires = ["VIEW_CHANNEL"]
[ops.get.response]
include = ["/id"]
"#;
        let err = load_toml(src).unwrap_err();
        assert!(err.contains("https"), "{err}");
    }

    #[test]
    fn unknown_permission_fails() {
        let src = r#"
id = "demo"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
[auth]
kind = "none"
[ops.get]
method = "GET"
path = "/things"
access = "read"
requires = ["SUPER_USER"]
[ops.get.response]
include = ["/id"]
"#;
        let err = load_toml(src).unwrap_err();
        assert!(err.contains("SUPER_USER"), "{err}");
    }

    fn demo_manifest(op_block: &str) -> String {
        format!(
            r#"
id = "demo"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
[auth]
kind = "none"
{op_block}
"#
        )
    }

    #[test]
    fn three_tier_access_parses() {
        let src = demo_manifest(
            r#"
[ops.status]
method = "GET"
path = "/status"
access = "read"
[ops.status.response]
include = ["/ok"]

[ops.note]
method = "POST"
path = "/note"
access = "auto_write"
[ops.note.params.body]
in = "body"
type = "string"
source = "model"
[ops.note.response]
include = ["/ok"]

[ops.wipe]
method = "POST"
path = "/wipe"
access = "confirm_write"
preview = "Wipe {body}?"
[ops.wipe.params.body]
in = "body"
type = "string"
source = "model"
[ops.wipe.response]
include = ["/ok"]
"#,
        );
        let manifest = load_toml(&src).expect("three tiers");
        assert_eq!(manifest.ops["status"].access, Access::Read);
        assert!(!manifest.ops["status"].confirm);
        assert_eq!(manifest.ops["note"].access, Access::AutoWrite);
        assert!(!manifest.ops["note"].confirm);
        assert_eq!(manifest.ops["wipe"].access, Access::ConfirmWrite);
        assert!(manifest.ops["wipe"].confirm);
    }

    #[test]
    fn legacy_write_self_maps_to_confirm_write() {
        let src = demo_manifest(
            r#"
[ops.add]
method = "POST"
path = "/add"
access = "write_self"
confirm = true
requires = ["VIEW_CHANNEL", "SEND_MESSAGES"]
[ops.add.response]
include = ["/ok"]
"#,
        );
        let manifest = load_toml(&src).expect("legacy write");
        assert_eq!(manifest.ops["add"].access, Access::ConfirmWrite);
        assert!(manifest.ops["add"].confirm);
    }

    #[test]
    fn omitted_write_access_never_becomes_auto_write() {
        let src = demo_manifest(
            r#"
[ops.add]
method = "POST"
path = "/add"
[ops.add.response]
include = ["/ok"]
"#,
        );
        let manifest = load_toml(&src).expect("omitted write access");
        assert_eq!(manifest.ops["add"].access, Access::ConfirmWrite);
        assert!(manifest.ops["add"].confirm);
    }

    #[test]
    fn omitted_get_access_stays_read() {
        let src = demo_manifest(
            r#"
[ops.get]
method = "GET"
path = "/things"
[ops.get.response]
include = ["/id"]
"#,
        );
        let manifest = load_toml(&src).expect("omitted read access");
        assert_eq!(manifest.ops["get"].access, Access::Read);
        assert!(!manifest.ops["get"].confirm);
    }

    #[test]
    fn invalid_access_is_rejected() {
        let src = demo_manifest(
            r#"
[ops.get]
method = "GET"
path = "/things"
access = "write"
[ops.get.response]
include = ["/id"]
"#,
        );
        let err = load_toml(&src).unwrap_err();
        assert!(
            err.to_lowercase().contains("unknown")
                || err.contains("write")
                || err.contains("access"),
            "{err}"
        );
    }

    #[test]
    fn legacy_write_without_confirm_is_rejected() {
        let src = demo_manifest(
            r#"
[ops.add]
method = "POST"
path = "/add"
access = "write_self"
confirm = false
[ops.add.response]
include = ["/ok"]
"#,
        );
        let err = load_toml(&src).unwrap_err();
        assert!(err.contains("confirm"), "{err}");
    }

    #[test]
    fn auto_write_cannot_request_confirm() {
        let src = demo_manifest(
            r#"
[ops.note]
method = "POST"
path = "/note"
access = "auto_write"
confirm = true
[ops.note.response]
include = ["/ok"]
"#,
        );
        let err = load_toml(&src).unwrap_err();
        assert!(err.contains("auto_write"), "{err}");
    }

    #[test]
    fn invoker_can_view_param_must_name_a_bound_param() {
        let src = demo_manifest(
            r#"
[ops.create]
method = "POST"
path = "/channels/{channel_id}/event"
access = "confirm_write"
preview = "Create {title}?"
[ops.create.params.channel_id]
in = "path"
type = "string"
source = "model"
pattern = "^[0-9]{5,25}$"
[ops.create.params.title]
in = "body"
type = "string"
source = "model"
[[ops.create.guards]]
kind = "invoker_can_view"
param = "missing"
[ops.create.response]
include = ["/ok"]
"#,
        );
        let err = load_toml(&src).unwrap_err();
        assert!(err.contains("not a param"), "{err}");
    }

    #[test]
    fn write_response_guards_need_a_preflight() {
        let src = demo_manifest(
            r#"
[ops.create]
method = "POST"
path = "/event"
access = "confirm_write"
preview = "Create?"
[[ops.create.guards]]
kind = "invoker_can_view"
pointer = "/channelId"
[ops.create.response]
include = ["/ok"]
"#,
        );
        let err = load_toml(&src).unwrap_err();
        assert!(err.contains("preflight"), "{err}");
    }

    #[test]
    fn preview_placeholder_must_be_a_param() {
        let src = demo_manifest(
            r#"
[ops.wipe]
method = "POST"
path = "/wipe"
access = "confirm_write"
preview = "Wipe {missing}?"
[ops.wipe.response]
include = ["/ok"]
"#,
        );
        let err = load_toml(&src).unwrap_err();
        assert!(err.contains("missing"), "{err}");
    }

    #[test]
    fn builtin_raidhelper_uses_three_tier_access() {
        let manifests = load_builtin().expect("raidhelper manifest");
        assert_eq!(manifests[0].ops["get_event"].access, Access::Read);
        assert_eq!(manifests[0].ops["get_roster"].access, Access::Read);
        assert_eq!(manifests[0].ops["list_events"].access, Access::Read);
        assert_eq!(manifests[0].ops["add_signup"].access, Access::ConfirmWrite);
        assert!(manifests[0].ops["add_signup"].preview.is_some());
        assert_eq!(
            manifests[0].ops["create_event"].access,
            Access::ConfirmWrite
        );
        assert!(manifests[0].ops["create_event"].preview.is_some());
        assert_eq!(manifests[0].timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(manifests[0].output_max_bytes, DEFAULT_OUTPUT_MAX_BYTES);
    }

    #[test]
    fn timeout_and_output_caps_reject_zero_and_absurd_values() {
        let zero = r#"
id = "demo"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
timeout_secs = 0
[auth]
kind = "none"
[ops.status]
method = "GET"
path = "/status"
access = "read"
[ops.status.response]
include = ["/ok"]
"#;
        let err = load_toml(zero).unwrap_err();
        assert!(err.contains("timeout_secs"), "{err}");

        let huge = r#"
id = "demo"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
timeout_secs = 600
[auth]
kind = "none"
[ops.status]
method = "GET"
path = "/status"
access = "read"
[ops.status.response]
include = ["/ok"]
"#;
        let err = load_toml(huge).unwrap_err();
        assert!(err.contains("timeout_secs"), "{err}");

        let op_zero = demo_manifest(
            r#"
[ops.status]
method = "GET"
path = "/status"
access = "read"
timeout_secs = 0
[ops.status.response]
include = ["/ok"]
"#,
        );
        let err = load_toml(&op_zero).unwrap_err();
        assert!(err.contains("timeout_secs"), "{err}");

        let output_zero = r#"
id = "demo"
display_name = "Demo"
base_url = "https://example.com/api"
response_max_bytes = 1024
output_max_bytes = 0
[auth]
kind = "none"
[ops.status]
method = "GET"
path = "/status"
access = "read"
[ops.status.response]
include = ["/ok"]
"#;
        let err = load_toml(output_zero).unwrap_err();
        assert!(err.contains("output_max_bytes"), "{err}");
    }

    #[test]
    fn omitted_timeout_and_output_cap_use_defaults() {
        let src = demo_manifest(
            r#"
[ops.status]
method = "GET"
path = "/status"
access = "read"
[ops.status.response]
include = ["/ok"]
"#,
        );
        let manifest = load_toml(&src).unwrap();
        assert_eq!(manifest.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(manifest.output_max_bytes, DEFAULT_OUTPUT_MAX_BYTES);
        let op = manifest.op("status").unwrap();
        assert_eq!(
            manifest.timeout_for(op),
            std::time::Duration::from_secs(DEFAULT_TIMEOUT_SECS)
        );
    }
}
