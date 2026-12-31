//! Secret-free manifest diagnostics. Every message names the file, and when
//! known the integration, tool, and field. Values from the source are not copied.

use std::fmt;

/// One validation problem. `render` is safe for CLI, logs, and Discord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub file: String,
    pub integration: Option<String>,
    pub tool: Option<String>,
    pub field: Option<String>,
    pub message: String,
}

impl Diagnostic {
    pub fn new(
        file: impl Into<String>,
        integration: Option<String>,
        tool: Option<String>,
        field: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            file: file.into(),
            integration,
            tool,
            field,
            message: message.into(),
        }
    }

    pub fn file_only(file: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(file, None, None, None, message)
    }

    pub fn render(&self) -> String {
        let mut parts = vec![self.file.clone()];
        if let Some(id) = &self.integration {
            parts.push(format!("integration `{id}`"));
        }
        if let Some(tool) = &self.tool {
            parts.push(format!("tool `{tool}`"));
        }
        if let Some(field) = &self.field {
            parts.push(format!("field `{field}`"));
        }
        format!("{}: {}", parts.join(": "), self.message)
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.render())
    }
}

/// Drop parse-error source snippets and quoted values so a misplaced secret
/// cannot appear in CLI, logs, or Discord.
pub fn summarize_parse_error(raw: &str) -> String {
    let mut kept = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_source_snippet(trimmed) {
            continue;
        }
        kept.push(redact_text(trimmed));
    }
    if kept.is_empty() {
        return "manifest is not valid TOML or JSON".into();
    }
    kept.join("; ")
}

fn is_source_snippet(line: &str) -> bool {
    if line.starts_with('|')
        || line
            .chars()
            .all(|c| c == '^' || c == '-' || c.is_whitespace())
    {
        return true;
    }
    let mut saw_digit = false;
    for c in line.chars() {
        if c.is_ascii_digit() {
            saw_digit = true;
            continue;
        }
        if c.is_whitespace() {
            continue;
        }
        return saw_digit && c == '|';
    }
    false
}

/// Replace quoted literals and obvious credential assignments. Field names stay.
pub fn redact_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' || c == '\'' {
            out.push(c);
            out.push_str("[redacted]");
            out.push(c);
            while let Some(inner) = chars.next() {
                if inner == '\\' {
                    let _ = chars.next();
                    continue;
                }
                if inner == c {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    redact_assignments(&out)
}

fn redact_assignments(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "authorization:",
        "bearer ",
        "api_key=",
        "api-key=",
        "token=",
        "secret=",
        "password=",
    ];
    for marker in MARKERS {
        if let Some(at) = lower.find(marker) {
            let keep = at + marker.len();
            let mut redacted = raw[..keep].to_string();
            redacted.push_str("[redacted]");
            return redacted;
        }
    }
    raw.to_string()
}

/// Pull `ops.<op>` or `tool '<name>'` out of a validator message.
pub fn tool_from_message(integration: Option<&str>, message: &str) -> Option<String> {
    if let Some(rest) = message.strip_prefix("op '") {
        if let Some(end) = rest.find('\'') {
            let op = &rest[..end];
            return Some(match integration {
                Some(id) => format!("{id}__{op}"),
                None => op.to_string(),
            });
        }
    }
    if let Some(rest) = message.strip_prefix("tool name '") {
        if let Some(end) = rest.find('\'') {
            return Some(rest[..end].to_string());
        }
    }
    if let Some(rest) = message.strip_prefix("tool '") {
        if let Some(end) = rest.find('\'') {
            return Some(rest[..end].to_string());
        }
    }
    None
}

/// Best-effort field path from a validator message.
pub fn field_from_message(message: &str) -> Option<String> {
    const FIELDS: &[&str] = &[
        "timeout_secs",
        "output_max_bytes",
        "response_max_bytes",
        "display_name",
        "base_url",
        "max_body_bytes",
        "event_pointer",
        "timestamp_header",
        "delivery_id_header",
        "signature_prefix",
        "access",
        "confirm",
        "preview",
        "preflight",
        "requires",
        "pattern",
        "max_length",
        "path",
        "auth",
        "header",
        "secret",
        "id",
    ];
    if let Some(rest) = message.strip_prefix("op '") {
        if let Some(end) = rest.find('\'') {
            let op = &rest[..end];
            let tail = rest[end + 1..].trim();
            if let Some(param) = tail.strip_prefix("param '") {
                if let Some(pend) = param.find('\'') {
                    return Some(format!("ops.{op}.params.{}", &param[..pend]));
                }
            }
            if tail.starts_with("path ") || tail.contains(" path") {
                return Some(format!("ops.{op}.path"));
            }
            for field in FIELDS {
                if tail.contains(field) {
                    return Some(format!("ops.{op}.{field}"));
                }
            }
            return Some(format!("ops.{op}"));
        }
    }
    if message.starts_with("inbound ") {
        for field in FIELDS {
            if message.contains(field) {
                return Some(format!("inbound.{field}"));
            }
        }
        return Some("inbound".into());
    }
    for field in FIELDS {
        if message.starts_with(field) || message.contains(&format!("{field} ")) {
            return Some((*field).to_string());
        }
    }
    if message.contains("unknown field") {
        if let Some(start) = message.find('`') {
            let rest = &message[start + 1..];
            if let Some(end) = rest.find('`') {
                return Some(rest[..end].to_string());
            }
        }
    }
    None
}

pub fn issues_to_diagnostics(
    file: &str,
    integration: Option<&str>,
    messages: impl IntoIterator<Item = String>,
) -> Vec<Diagnostic> {
    messages
        .into_iter()
        .map(|message| {
            let tool = tool_from_message(integration, &message);
            let field = field_from_message(&message);
            Diagnostic::new(file, integration.map(str::to_string), tool, field, message)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_names_file_tool_and_field() {
        let diagnostic = Diagnostic::new(
            "custom.toml",
            Some("demo".into()),
            Some("demo__get".into()),
            Some("ops.get.timeout_secs".into()),
            "timeout_secs must be between 1 and 30",
        );
        let text = diagnostic.render();
        assert!(text.contains("custom.toml"), "{text}");
        assert!(text.contains("demo__get"), "{text}");
        assert!(text.contains("ops.get.timeout_secs"), "{text}");
        assert!(
            text.contains("timeout_secs must be between 1 and 30"),
            "{text}"
        );
    }

    #[test]
    fn parse_errors_drop_source_lines_and_quoted_values() {
        let raw = "\
TOML parse error at line 5, column 11
  |
5 | api_key = \"super-secret-value\"
  |           ^^^^^^^^^^^^^^^^^^^^
unknown field `api_key`
";
        let summary = summarize_parse_error(raw);
        assert!(summary.contains("unknown field"), "{summary}");
        assert!(!summary.contains("super-secret-value"), "{summary}");
        assert!(!summary.contains("api_key ="), "{summary}");
    }

    #[test]
    fn json_type_errors_redact_the_value() {
        let raw = "invalid type: string \"live-token-value\", expected u64 at line 3 column 18";
        let summary = summarize_parse_error(raw);
        assert!(!summary.contains("live-token-value"), "{summary}");
        assert!(summary.contains("[redacted]"), "{summary}");
    }

    #[test]
    fn assignment_redaction_hides_bearer_tokens() {
        let text = redact_text("auth failed Authorization: Bearer abc.def.ghi");
        assert!(!text.contains("abc.def.ghi"), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
    }
}
