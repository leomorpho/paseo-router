//! Plain data read from Paseo, plus the pure rules that classify it.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct Agent {
    pub id: String,
    pub title: String,
    pub provider: String,
    pub model: String,
    pub mode: Option<String>,
    pub effort: Option<String>,
    pub status: String,
    pub cwd: String,
    pub labels: BTreeMap<String, String>,
    pub attention: Option<String>,
    pub pending_permissions: usize,
    pub archived: bool,
    pub background: bool,
}

fn text(v: &Value, key: &str) -> Option<String> {
    v[key].as_str().map(str::to_owned)
}

impl Agent {
    pub fn parse(v: &Value) -> Option<Agent> {
        Some(Agent {
            id: text(v, "id")?,
            title: text(v, "title").unwrap_or_default(),
            provider: text(v, "provider")?,
            model: text(v, "model").or_else(|| text(&v["runtimeInfo"], "model")).unwrap_or_default(),
            mode: text(v, "currentModeId"),
            effort: text(v, "effectiveThinkingOptionId").or_else(|| text(v, "thinkingOptionId")),
            status: text(v, "status")?,
            cwd: text(v, "cwd").unwrap_or_default(),
            labels: serde_json::from_value(v["labels"].clone()).unwrap_or_default(),
            attention: text(v, "attentionReason"),
            pending_permissions: v["pendingPermissions"].as_array().map_or(0, Vec::len),
            archived: v["archivedAt"].is_string(),
            background: v["background"] == true || v["internal"] == true,
        })
    }

    pub fn busy(&self) -> bool {
        matches!(self.status.as_str(), "running" | "initializing")
    }
}

/// The end of a conversation, read fresh before every decision that acts on it.
#[derive(Debug, Clone, Default)]
pub struct Tail {
    pub agent: Agent,
    pub epoch: String,
    pub seq: u64,
    pub last_text: Option<String>,
    pub last_at: i64,
    /// A tool of the interrupted turn that never reported a result and may have had outside effects.
    pub open_tool: Option<String>,
}

impl Tail {
    pub fn parse(p: &Value) -> Option<Tail> {
        let entries = p["entries"].as_array()?;
        let last = entries.last();
        let mut open_tool = None;
        for entry in entries.iter().rev() {
            let item = &entry["item"];
            match item["type"].as_str() {
                Some("user_message") => break,
                Some("tool_call") if matches!(item["status"].as_str(), Some("running" | "canceled")) => {
                    let kind = item["detail"]["type"].as_str().unwrap_or("unknown");
                    if !matches!(kind, "read" | "search" | "fetch" | "edit" | "write" | "plan" | "plain_text") {
                        open_tool = Some(text(item, "name").unwrap_or_else(|| kind.into()));
                    }
                }
                _ => {}
            }
        }
        Some(Tail {
            agent: Agent::parse(&p["agent"])?,
            epoch: text(p, "epoch").unwrap_or_default(),
            seq: p["window"]["maxSeq"].as_u64()?,
            last_text: last
                .filter(|e| e["item"]["type"] == "assistant_message")
                .and_then(|e| text(&e["item"], "text")),
            last_at: last.and_then(|e| e["timestamp"].as_str()).and_then(parse_iso).unwrap_or(0),
            open_tool,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Window {
    pub id: String,
    pub label: String,
    pub used: f64,
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub id: String,
    pub source: String,
    pub plan: String,
    /// None when the usage could not be read.
    pub windows: Option<Vec<Window>>,
    pub credits: f64,
    pub extra_usage: bool,
}

impl Report {
    pub fn parse(v: &Value) -> Option<Report> {
        let r = &v["report"];
        let windows = (r["status"] == "available").then(|| {
            r["windows"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|w| {
                    let used = w["usedPct"].as_f64().or_else(|| w["remainingPct"].as_f64().map(|p| 100.0 - p))?;
                    Some(Window {
                        id: text(w, "id")?,
                        label: text(w, "label").unwrap_or_default(),
                        used,
                        resets_at: w["resetsAt"].as_str().and_then(parse_iso),
                    })
                })
                .collect::<Vec<_>>()
        });
        let credits = r["balances"].as_array().into_iter().flatten();
        let details = r["details"].as_array().into_iter().flatten();
        Some(Report {
            id: text(v, "id")?,
            source: text(v, "sourceId")?,
            plan: text(r, "planLabel").unwrap_or_default(),
            // An account that reports no windows has no subscription quota to rely on.
            windows: windows.filter(|w| !w.is_empty()),
            credits: credits.filter_map(|b| b["remaining"].as_f64()).sum(),
            extra_usage: details
                .filter(|d| d["id"] == "extra_usage")
                .any(|d| !d["value"].as_str().unwrap_or("").eq_ignore_ascii_case("disabled")),
        })
    }
}

#[derive(Debug, Clone)]
pub struct Model {
    pub id: String,
    pub efforts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Architect,
    Worker,
    Mechanical,
}

pub const TIERS: [Tier; 3] = [Tier::Architect, Tier::Worker, Tier::Mechanical];

impl Tier {
    pub fn name(self) -> &'static str {
        match self {
            Tier::Architect => "architect",
            Tier::Worker => "worker",
            Tier::Mechanical => "mechanical",
        }
    }
    pub fn parse(s: &str) -> Option<Tier> {
        TIERS.into_iter().find(|t| t.name() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Category {
    Quota,
    /// Rate limited, but only usage can tell a spent subscription from a short burst limit.
    RateLimit,
    Outage,
    Auth,
    Billing,
    Context,
    Other,
}

const ERROR_PREFIX: &str = "[System Error] ";

/// Paseo records a failed turn as `[System Error] <message>\n\ncode: <code>[\n\n<diagnostic>]`.
pub fn classify(entry: &str) -> Option<(Category, String)> {
    let body = entry.strip_prefix(ERROR_PREFIX)?;
    let code = body
        .rsplit("\n\n")
        .find_map(|part| part.strip_prefix("code: "))
        .unwrap_or("")
        .trim()
        .to_owned();
    let lower = body.to_ascii_lowercase();
    let category = match code.as_str() {
        "usageLimitExceeded" => Category::Quota,
        "rate_limit" if lower.contains("hit your") && lower.contains("limit") => Category::Quota,
        "rate_limit" | "rateLimitExceeded" => Category::RateLimit,
        "overloaded" | "overloaded_error" | "server_error" | "serverOverloaded" | "internalServerError"
        | "httpConnectionFailed" | "responseStreamConnectionFailed" | "responseStreamDisconnected"
        | "responseTooManyFailedAttempts" => Category::Outage,
        "authentication_failed" | "unauthorized" | "oauth_org_not_allowed" => Category::Auth,
        "billing_error" => Category::Billing,
        "contextWindowExceeded" | "model_context_window_exceeded" => Category::Context,
        _ => Category::Other,
    };
    Some((category, code))
}

/// Seconds since the epoch for `YYYY-MM-DDTHH:MM:SS[.fff]` followed by `Z` or `+HH:MM`. Paseo sends
/// `Z`, but passes on the offsets Anthropic's usage endpoint returns.
pub fn parse_iso(s: &str) -> Option<i64> {
    let n = |a: usize, b: usize| s.get(a..b)?.parse::<i64>().ok();
    let zone = s.get(19..)?.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone.as_bytes() {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), _, _, b':', _, _] => {
            let seconds = zone[1..3].parse::<i64>().ok()? * 3600 + zone[4..6].parse::<i64>().ok()? * 60;
            if *sign == b'+' { seconds } else { -seconds }
        }
        _ => return None,
    };
    let (y, m, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days * 86_400 + n(11, 13)? * 3600 + n(14, 16)? * 60 + n(17, 19)? - offset)
}

pub fn iso(t: i64) -> String {
    let (days, s) = (t.div_euclid(86_400) + 719_468, t.rem_euclid(86_400));
    let era = days.div_euclid(146_097);
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let d = doy - (153 * mp + 2) / 5 + 1;
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}
