//! Text of the approval card a gateway request shows.
use crate::card_text::escape_invisibles;
use anyhow::{Result, bail};
use jsrt::regex::{Regex, literal, test};
use jsrt::{Value, json, string};
use std::sync::LazyLock;

/// ts: src/gateway-approval-summary.ts#markedCut
///
/// Cuts a long value with a visible marker, so the approver knows text is missing.
pub fn marked_cut(value: &str, max: usize) -> String {
    let length = string::len(value);
    if length <= max {
        return value.to_string();
    }
    // Room for the longest count; never split a surrogate pair.
    let kept = string::head(value, max.saturating_sub(40));
    format!("{kept} … {} more characters not shown", length - string::len(kept))
}

fn before_query(text: &str) -> &str {
    text.split(['?', '#']).next().unwrap_or("")
}

/// ts: src/gateway-approval-summary.ts#normalizeGatewayApprovalSummary
///
/// One normalization boundary for OneCLI's native summary and compatible gateways.
pub fn normalize_gateway_approval_summary(request: &Value, summary: Option<&Value>) -> Value {
    let text = |key: &str| request.get(key).and_then(Value::as_str).unwrap_or("");
    let action = summary.and_then(|s| s.get("action")).and_then(Value::as_str).filter(|a| !a.is_empty());
    let fallback = if matches!(text("method"), "GET" | "HEAD") {
        "Read from an external service"
    } else {
        "Send a request that may change external data"
    };
    let resource = format!("{} {}{}", text("method"), text("host"), before_query(text("path")));
    let mut out = json!({
        "agent": marked_cut(text("agent"), 120),
        "action": marked_cut(action.unwrap_or(fallback), 600),
        "resource": marked_cut(&resource, 600),
        "reason": "The gateway policy requires human approval for this request.",
    });
    if let Some(details) = summary.and_then(|s| s.get("details")).and_then(Value::as_array) {
        let part = |detail: &Value, key: &str, max| {
            marked_cut(&detail.get(key).map_or_else(|| "undefined".into(), jsrt::json::to_text), max)
        };
        let shown =
            details.iter().take(6).map(|d| json!({"label": part(d, "label", 80), "value": part(d, "value", 600)}));
        out["details"] = shown.collect();
        if details.len() > 6 {
            out["omittedDetails"] = json!(details.len() - 6);
        }
    }
    out
}

// Gateway values are Markdown text, not fenced JSON: keep ordinary whitespace
// and backticks, while making bidi/hidden characters visible.
fn visible(text: &str) -> String {
    text.split_inclusive(['\t', '\r', '\n', '`'])
        .map(|part| match part.chars().next_back() {
            Some(last @ ('\t' | '\r' | '\n' | '`')) => {
                escape_invisibles(&part[..part.len() - last.len_utf8()]) + last.encode_utf8(&mut [0; 4])
            }
            _ => escape_invisibles(part),
        })
        .collect()
}

fn safe_multiline(text: &str) -> String {
    let mut out = String::new();
    for c in visible(text).chars() {
        if matches!(c, '\\' | '<' | '>' | '&' | '`' | '*' | '_' | '~' | '[' | ']' | '(' | ')') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn plain_title(text: &str) -> String {
    visible(&text.replace(['\r', '\n'], " "))
}

fn safe(text: &str) -> String {
    safe_multiline(&text.replace(['\r', '\n'], " "))
}

/// ts: src/gateway-approval-presentation.ts#MAX_CARD_TITLE_CHARS
///
/// A rough cap, counted after escaping: channels cap or clip titles (the
/// tightest at 60), some after expanding emoji names. A longer title or action
/// goes in full into the body under a fixed title.
pub const MAX_CARD_TITLE_CHARS: usize = 60;

const FIXED_TITLE: &str = "Approve external request";

static WEB_RESOURCE: LazyLock<Regex> = LazyLock::new(|| literal(r"^(?:[A-Z]+ |https?:)", ""));

#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct Presentation {
    pub title: String,
    pub question: String,
}

/// `undefined` leaves the key out; any other value that is not a whole number from 0 up is refused.
fn optional_count(value: Option<&Value>, error: &'static str) -> Result<u64> {
    match value {
        None => Ok(0),
        Some(value) => match value.as_f64() {
            // `-0` is a zero too.
            Some(n) if n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0 => Ok(n as u64),
            _ => bail!(error),
        },
    }
}

fn text_up_to(value: Option<&Value>, max: usize) -> Option<&str> {
    value.and_then(Value::as_str).filter(|text| string::len(text) <= max)
}

/// ts: src/gateway-approval-presentation.ts#gatewayApprovalPresentation
///
/// One renderer for every gateway; no inference of business intent from HTTP methods.
/// Text is never cut: the bridge posts long text in several blocks, and a channel that caps a
/// whole card refuses one too long, so the approval fails closed.
pub fn gateway_approval_presentation(request: &Value) -> Result<Presentation> {
    let text = |key: &str| request.get(key).and_then(Value::as_str).unwrap_or("");
    if let Some(fields) = request.get("displayFields") {
        return present_fields(text("title"), text("question"), fields);
    }
    let Some(summary) = request.get("summary").filter(|s| jsrt::json::truthy(s)) else {
        let title = safe(text("title"));
        let question = safe_multiline(text("question"));
        if string::len(&title) <= MAX_CARD_TITLE_CHARS {
            return Ok(Presentation { title: plain_title(text("title")), question });
        }
        return Ok(Presentation { title: FIXED_TITLE.into(), question: format!("*Request:* {title}\n{question}") });
    };
    present_summary(summary)
}

fn present_fields(title: &str, question: &str, fields: &Value) -> Result<Presentation> {
    let Some(fields) = fields.as_array().filter(|fields| fields.len() <= 24) else {
        bail!("Invalid gateway display fields");
    };
    let mut lines = vec![question.to_string()];
    for field in fields {
        let Some(label) = text_up_to(field.get("label"), 200).filter(|label| !label.is_empty()) else {
            bail!("Invalid gateway display label");
        };
        let value = field.get("value");
        match field.get("type").and_then(Value::as_str) {
            Some("list") => {
                let items = value.and_then(Value::as_array).filter(|items| items.len() <= 50);
                let items: Option<Vec<&str>> =
                    items.and_then(|items| items.iter().map(|item| text_up_to(Some(item), 8192)).collect());
                let Some(items) = items else { bail!("Invalid gateway display list") };
                let overflow = optional_count(field.get("overflow"), "Invalid gateway display overflow")?;
                lines.push(format!("*{}:*", safe(label)));
                lines.extend(items.into_iter().map(|item| format!("• {}", safe(item))));
                if overflow > 0 {
                    lines.push(format!("… {overflow} additional items"));
                }
            }
            Some("text" | "long_text") if text_up_to(value, 32768).is_some() => {
                let value = text_up_to(value, 32768).unwrap_or_default();
                lines.push(format!("*{}:* {}", safe(label), safe_multiline(value)));
            }
            _ => bail!("Invalid gateway display value"),
        }
    }
    let mut out = Presentation { title: title.to_string(), question: lines.join("\n") };
    // Showing hidden characters can make a title too long for a channel, so a
    // title with any goes, shown, into the body under a fixed title.
    if plain_title(title) != title {
        out = Presentation {
            title: FIXED_TITLE.into(),
            question: format!("*Request:* {}\n{}", safe(title), out.question),
        };
    }
    if out.question.len() > 262_144 {
        bail!("Gateway display too large");
    }
    Ok(out)
}

fn present_summary(summary: &Value) -> Result<Presentation> {
    for field in ["agent", "action", "resource", "reason"] {
        if text_up_to(summary.get(field), 600).is_none_or(|text| string::trim(text).is_empty()) {
            bail!("Invalid gateway approval summary");
        }
    }
    let text = |key: &str| summary[key].as_str().unwrap_or("");
    let details = match summary.get("details") {
        None => &[][..],
        Some(Value::Array(details)) if details.len() <= 6 => details,
        Some(_) => bail!("Invalid gateway approval details"),
    };
    let omitted = optional_count(summary.get("omittedDetails"), "Invalid gateway approval details")?;
    let action = safe(text("action"));
    let resource = text("resource");
    let resource = safe(if test(&WEB_RESOURCE, resource) { before_query(resource) } else { resource });
    let agent = safe(text("agent"));
    let mut lines = if details.is_empty() {
        let reason = safe(text("reason"));
        vec![
            format!("*Agent:* {agent}"),
            format!("*Action:* {action}"),
            format!("*Resource:* {resource}"),
            format!("*Why approval:* {reason}"),
        ]
    } else {
        vec![format!("*Action:* {action}"), format!("*Agent:* {agent}"), format!("*Where:* {resource}")]
    };
    for detail in details {
        let (Some(label), Some(value)) = (text_up_to(detail.get("label"), 80), text_up_to(detail.get("value"), 600))
        else {
            bail!("Invalid gateway approval detail");
        };
        lines.push(format!("*{}:* {}", safe(label), safe(value)));
    }
    if omitted > 0 {
        lines.push(format!("… {omitted} more field{} not shown", if omitted == 1 { "" } else { "s" }));
    }
    lines.push(
        if details.is_empty() {
            "Approve allows this request once. It does not connect an account or change its permissions."
        } else {
            "Approve once to allow this action."
        }
        .into(),
    );
    let title = if details.is_empty() {
        FIXED_TITLE.into()
    } else if string::len(&action) <= MAX_CARD_TITLE_CHARS {
        plain_title(text("action"))
    } else {
        "Approve this action".into()
    };
    Ok(Presentation { title, question: lines.join("\n") })
}
