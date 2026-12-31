//! The send_card parts check. Host and container ran a copy each; both use this one now.
use jsrt::{Map, Value, json, string};

// Per card, so every platform takes the whole card. The chart limits are what
// Slack draws natively; past 10,000 characters Slack swaps a table for plain
// text cut at 3,000; text and fields stay well under Slack's 3,000 and 2,000,
// since its adapter adds markup after this check. 10 parts, 30 table rows and
// 12,000 characters of text across the whole card keep the largest card well
// inside the 100 KB a Teams bot message may hold, which Teams measures on the
// JSON it receives, as UTF-16; and inside Slack's 50 blocks. Plain text children
// and link buttons aren't parts and have no count cap, so hundreds of them can
// still go over.
const PARTS: usize = 10;
const FIELDS: usize = 10;
const TABLES: usize = 1;
const TABLE_ROWS: usize = 30;
const TABLE_COLUMNS: usize = 6;
const TABLE_TEXT: usize = 10_000;
const CHARTS: usize = 2;
const CHART_POINTS: usize = 20;
const CHART_SERIES: usize = 12;
const TITLE: usize = 50;
const LABEL: usize = 20;
const TEXT: usize = 2_500;
const FIELD_TEXT: usize = 1_500;
const CARD_TEXT: usize = 12_000;

/// ts: src/channels/card-parts.ts#isRecord
/// ts: container/agent-runner/src/mcp-tools/card-parts.ts#isRecord
pub fn is_record(value: &Value) -> bool {
    value.is_object()
}

fn label(value: Option<&Value>, max: usize) -> Option<&str> {
    value.and_then(Value::as_str).filter(|text| !string::trim(text).is_empty() && string::len(text) <= max)
}

/// Length as Teams receives it: JSON escapes quote marks, backslashes and control characters.
fn size_in_json(text: &str) -> usize {
    string::len(&jsrt::json::quote(text)) - 2
}

/// ts: src/channels/card-parts.ts#isCardPart
/// ts: container/agent-runner/src/mcp-tools/card-parts.ts#isCardPart
///
/// A child with a type is a part; a text child keeps its old shape.
pub fn is_card_part(child: &Value) -> bool {
    child.get("type").is_some_and(Value::is_string) && !child.get("text").is_some_and(Value::is_string)
}

#[derive(Default)]
struct Count {
    fields: usize,
    tables: usize,
    charts: usize,
    parts: usize,
    text: usize,
}

impl Count {
    fn add(&mut self, text: Option<&Value>) {
        if let Some(text) = text.and_then(Value::as_str) {
            self.text += size_in_json(text);
        }
    }
}

/// ts: src/channels/card-parts.ts#cardProblems
/// ts: container/agent-runner/src/mcp-tools/card-parts.ts#cardProblems
///
/// Why the card can't be sent, each naming what to fix; empty when it can. Parts
/// are allowed by name, so none can carry a callback button.
pub fn card_problems(card: &Value) -> Vec<String> {
    let mut problems = Vec::new();
    let mut count = Count::default();
    count.add(card.get("title"));
    count.add(card.get("description"));
    for action in list(card.get("actions")) {
        count.add(action.get("label"));
        count.add(action.get("url"));
    }
    for (i, child) in list(card.get("children")).iter().enumerate() {
        if !is_card_part(child) {
            count.add(if child.is_object() { child.get("text") } else { Some(child) });
            continue;
        }
        count.parts += 1;
        let at = format!("children[{i}]");
        let none = Map::new();
        let props = child.get("props").and_then(Value::as_object).unwrap_or(&none);
        match child["type"].as_str().unwrap_or_default() {
            "Text" => check_text(props, &at, &mut count, &mut problems),
            "Fields" => check_fields(child, &at, &mut count, &mut problems),
            "Table" => problems.extend(check_table(props, &mut count).err().map(|why| format!("{at}: {why}"))),
            "Chart" => problems.extend(check_chart(props, &mut count).err().map(|why| format!("{at}: {why}"))),
            "Divider" => {}
            other => problems.push(format!("{at}: unknown part \"{other}\"; use Text, Fields, Table, Chart, Divider")),
        }
    }
    let mut cap = |n: usize, max: usize, what: &str| {
        if n > max {
            problems.push(format!("at most {max} {what} per card"));
        }
    };
    cap(count.parts, PARTS, "parts");
    cap(count.fields, FIELDS, "fields");
    cap(count.tables, TABLES, "Table");
    cap(count.charts, CHARTS, "Charts");
    if count.text > CARD_TEXT {
        problems.push(format!(
            "the card holds {} characters of text, with quote marks, backslashes, line breaks and control characters counting extra; at most {CARD_TEXT} per card",
            count.text
        ));
    }
    problems
}

fn list(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn check_text(props: &Map<String, Value>, at: &str, count: &mut Count, problems: &mut Vec<String>) {
    if label(props.get("content"), TEXT).is_none() {
        problems.push(format!("{at}: props.content must be text of at most {TEXT} characters"));
    } else {
        count.add(props.get("content"));
    }
    if props.get("style").is_some_and(|style| !matches!(style.as_str(), Some("plain" | "bold" | "muted"))) {
        problems.push(format!("{at}: props.style must be plain, bold or muted"));
    }
}

fn check_fields(child: &Value, at: &str, count: &mut Count, problems: &mut Vec<String>) {
    let fields = list(child.get("children"));
    if fields.is_empty() {
        return problems.push(format!("{at}: Fields needs at least one Field in children"));
    }
    count.fields += fields.len();
    for (j, field) in fields.iter().enumerate() {
        let at = format!("{at}.children[{j}]");
        if field.get("type").and_then(Value::as_str) != Some("Field") {
            problems.push(format!("{at}: Fields holds only Field parts"));
            continue;
        }
        let prop = |key: &str| field.get("props").and_then(|props| props.get(key));
        let value = prop("value").map(|v| if v.is_number() { json!(jsrt::json::to_text(v)) } else { v.clone() });
        let (Some(name), Some(text)) = (label(prop("label"), FIELD_TEXT), label(value.as_ref(), FIELD_TEXT)) else {
            problems.push(format!("{at}: a Field needs props.label and props.value"));
            continue;
        };
        if string::len(name) + string::len(text) > FIELD_TEXT {
            problems.push(format!("{at}: at most {FIELD_TEXT} characters"));
            continue;
        }
        count.text += size_in_json(name) + size_in_json(text);
    }
}

fn check_table(props: &Map<String, Value>, count: &mut Count) -> Result<(), String> {
    count.tables += 1;
    let headers = list(props.get("headers"));
    if headers.is_empty() || !headers.iter().all(Value::is_string) {
        return Err("props.headers must be a list of column names".into());
    }
    if headers.len() > TABLE_COLUMNS {
        return Err(format!("at most {TABLE_COLUMNS} columns"));
    }
    let Some(rows) = props.get("rows").and_then(Value::as_array) else {
        return Err("props.rows must be a list of rows".into());
    };
    if rows.len() > TABLE_ROWS {
        return Err(format!("at most {TABLE_ROWS} rows"));
    }
    let mut cells: Vec<String> = headers.iter().map(jsrt::json::to_text).collect();
    for (r, row) in rows.iter().enumerate() {
        let Some(row) = row.as_array() else { return Err(format!("row {r} must be a list of cells")) };
        if row.len() != headers.len() {
            return Err(format!("row {r} has {} cells, expected {}", row.len(), headers.len()));
        }
        if !row.iter().all(|cell| cell.is_string() || cell.is_number()) {
            return Err(format!("row {r}: a cell must be text or a number"));
        }
        cells.extend(row.iter().map(jsrt::json::to_text));
    }
    if cells.iter().all(|cell| string::trim(cell).is_empty()) {
        return Err("the table has no text in its headers or cells".into());
    }
    if let Some(align) = props.get("align") {
        let known = |a: &Value| matches!(a.as_str(), Some("left" | "center" | "right"));
        if !align.as_array().is_some_and(|align| align.len() <= headers.len() && align.iter().all(known)) {
            return Err("props.align must list left, center or right, one per column at most".into());
        }
    }
    let caption = props.get("caption");
    if caption.is_some_and(|caption| !caption.is_string()) {
        return Err("props.caption must be text".into());
    }
    let length: usize =
        cells.iter().map(|c| string::len(c)).sum::<usize>() + caption.and_then(Value::as_str).map_or(0, string::len);
    if length > TABLE_TEXT {
        return Err(format!("the table holds {length} characters of text; at most {TABLE_TEXT}"));
    }
    count.text += cells.iter().map(|c| size_in_json(c)).sum::<usize>();
    count.add(caption);
    Ok(())
}

/// A repeat as `new Set` sees it: objects are never equal to each other.
fn has_repeats(values: &[&Value]) -> bool {
    let plain = |v: &Value| !v.is_object() && !v.is_array();
    values.iter().enumerate().any(|(i, a)| plain(a) && values[..i].contains(a))
}

fn check_chart(props: &Map<String, Value>, count: &mut Count) -> Result<(), String> {
    count.charts += 1;
    let none = Map::new();
    let chart = props.get("chart").and_then(Value::as_object).unwrap_or(&none);
    if label(props.get("title"), TITLE).is_none() {
        return Err(format!("props.title must be text of at most {TITLE} characters"));
    }
    const MISSING: &Value = &Value::Null;
    let labels: Vec<&Value> = match chart.get("type").and_then(Value::as_str) {
        Some("pie") => {
            let segments = list(chart.get("segments"));
            if segments.is_empty() || segments.len() > CHART_SERIES {
                return Err(format!("props.chart.segments must list 1 to {CHART_SERIES} slices"));
            }
            let good = |s: &Value| s.get("value").and_then(Value::as_f64).is_some_and(|n| n > 0.0);
            if let Some(bad) = segments.iter().position(|s| !good(s)) {
                return Err(format!("props.chart.segments[{bad}].value must be a number above 0"));
            }
            let labels: Vec<&Value> = segments.iter().map(|s| s.get("label").unwrap_or(MISSING)).collect();
            if has_repeats(&labels) {
                return Err("slice labels must not repeat".into());
            }
            labels
        }
        Some("bar" | "line" | "area") => {
            let categories = list(chart.get("categories"));
            if categories.is_empty() || categories.len() > CHART_POINTS {
                return Err(format!("props.chart.categories must list 1 to {CHART_POINTS} categories"));
            }
            let series = list(chart.get("series"));
            if series.is_empty() || series.len() > CHART_SERIES {
                return Err(format!("props.chart.series must list 1 to {CHART_SERIES} series"));
            }
            for s in series {
                let values = list(s.get("values"));
                let name = s.get("name").map_or_else(|| "undefined".into(), jsrt::json::to_text);
                if values.len() != categories.len() {
                    return Err(format!(
                        "series \"{name}\" has {} values, expected {}",
                        values.len(),
                        categories.len()
                    ));
                }
                if !values.iter().all(Value::is_number) {
                    return Err(format!("series \"{name}\": values must be numbers"));
                }
            }
            let categories: Vec<&Value> = categories.iter().collect();
            let names: Vec<&Value> = series.iter().map(|s| s.get("name").unwrap_or(MISSING)).collect();
            if has_repeats(&categories) || has_repeats(&names) {
                return Err("categories and series names must not repeat".into());
            }
            for axis in [chart.get("xLabel"), chart.get("yLabel")] {
                if axis.is_some() && label(axis, TITLE).is_none() {
                    return Err(format!("axis labels must be text of at most {TITLE} characters"));
                }
            }
            count.add(chart.get("xLabel"));
            count.add(chart.get("yLabel"));
            [categories, names].concat()
        }
        _ => return Err("props.chart.type must be pie, bar, line or area".into()),
    };
    if !labels.iter().all(|value| label(Some(value), LABEL).is_some()) {
        return Err(format!("each label must be text of at most {LABEL} characters"));
    }
    count.add(props.get("title"));
    for value in labels {
        count.add(Some(value));
    }
    Ok(())
}
