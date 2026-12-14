//! Platform-independent quota models, JSON parsers, time math, and formatting.

use serde_json::Value;

pub const SEGMENTS: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Claude,
    Google,
    ChatGpt,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Google => "Google",
            Provider::ChatGpt => "ChatGPT",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayMode {
    Used,
    Remaining,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Limit {
    /// Percentage used in 0.0..=100.0 (consistent across all providers).
    pub percent_used: f64,
    /// Unix timestamp (seconds) when this quota window resets.
    pub resets_at: Option<i64>,
}

impl Limit {
    pub fn displayed_percent(self, mode: DisplayMode) -> f64 {
        match mode {
            DisplayMode::Used => self.percent_used.clamp(0.0, 100.0),
            DisplayMode::Remaining => (100.0 - self.percent_used).clamp(0.0, 100.0),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProviderUsage {
    pub session: Option<Limit>,
    pub weekly: Option<Limit>,
    pub plan: Option<String>,
}

impl ProviderUsage {
    /// Soonest future reset timestamp across active windows.
    pub fn next_reset_after(&self, now: i64) -> Option<i64> {
        [
            self.session.and_then(|l| l.resets_at),
            self.weekly.and_then(|l| l.resets_at),
        ]
        .into_iter()
        .flatten()
        .filter(|&t| t > now)
        .min()
    }
}

#[derive(Debug, PartialEq)]
pub struct ClaudeCredentials {
    pub access_token: String,
    pub expires_at_ms: Option<i64>,
}

#[derive(Debug, PartialEq)]
pub struct ChatGptCredentials {
    pub access_token: String,
    pub account_id: Option<String>,
}

pub fn parse_claude_credentials(json: &str) -> Result<ClaudeCredentials, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("credentials: {e}"))?;
    let o = v
        .get("claudeAiOauth")
        .ok_or_else(|| "not logged in to Claude Code".to_string())?;
    let access_token = o
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "no access token".to_string())?
        .to_owned();
    Ok(ClaudeCredentials {
        access_token,
        expires_at_ms: o.get("expiresAt").and_then(Value::as_i64),
    })
}

pub fn parse_chatgpt_credentials(json: &str) -> Result<ChatGptCredentials, String> {
    let v: Value = serde_json::from_str(json.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("codex auth: {e}"))?;
    let tokens = v.get("tokens");
    let access_token = tokens
        .and_then(|t| t.get("access_token"))
        .and_then(Value::as_str)
        .or_else(|| v.get("access_token").and_then(Value::as_str))
        .filter(|s| !s.is_empty());
    match access_token {
        Some(tok) => {
            let account_id = tokens
                .and_then(|t| t.get("account_id"))
                .and_then(Value::as_str)
                .or_else(|| v.get("account_id").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Ok(ChatGptCredentials {
                access_token: tok.to_owned(),
                account_id,
            })
        }
        None if v
            .get("OPENAI_API_KEY")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty()) =>
        {
            Err("API key mode (no ChatGPT plan)".into())
        }
        None => Err("Codex not logged in".into()),
    }
}

pub fn parse_claude_usage(body: &str) -> Result<ProviderUsage, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("bad response: {e}"))?;
    let session = claude_limit(&v, "five_hour", "session");
    let weekly = claude_limit(&v, "seven_day", "weekly_all");
    if session.is_none() && weekly.is_none() {
        return Err("no usage limits in response".into());
    }
    Ok(ProviderUsage {
        session,
        weekly,
        plan: None,
    })
}

fn claude_limit(v: &Value, key: &str, kind: &str) -> Option<Limit> {
    if let Some(o) = v.get(key).filter(|o| o.is_object()) {
        if let Some(p) = o
            .get("utilization")
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite())
        {
            return Some(Limit {
                percent_used: p.clamp(0.0, 100.0),
                resets_at: o
                    .get("resets_at")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339)
                    .filter(|&t| t > 0),
            });
        }
    }
    v.get("limits")?
        .as_array()?
        .iter()
        .find(|l| l["kind"] == kind)
        .and_then(|l| {
            let p = l.get("percent")?.as_f64().filter(|f| f.is_finite())?;
            Some(Limit {
                percent_used: p.clamp(0.0, 100.0),
                resets_at: l
                    .get("resets_at")
                    .and_then(Value::as_str)
                    .and_then(parse_rfc3339)
                    .filter(|&t| t > 0),
            })
        })
}

/// Parses the JSON emitted by `agy -p "/usage" --output-format json`.
/// Extracts Gemini Models `5h` and `weekly` buckets, converting `remaining_fraction`
/// (1.0 = full remaining) to `percent_used` (0.0..=100.0) so it matches Claude's format.
pub fn parse_google_usage(body: &str) -> Result<ProviderUsage, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("bad agy json: {e}"))?;
    if v.get("status").and_then(Value::as_str) == Some("ERROR") {
        let err = v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("agy returned error");
        return Err(truncate_err(err));
    }

    let groups = v
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .ok_or_else(|| "no quota groups in agy response".to_string())?;

    let gemini_group = groups
        .iter()
        .find(|g| {
            g.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.to_ascii_lowercase().contains("gemini"))
        })
        .or_else(|| {
            groups.iter().find(|g| {
                g.get("buckets")
                    .and_then(Value::as_array)
                    .is_some_and(|bs| {
                        bs.iter().any(|b| {
                            b.get("id")
                                .and_then(Value::as_str)
                                .is_some_and(|id| id.starts_with("gemini-"))
                        })
                    })
            })
        })
        .ok_or_else(|| "no Gemini group in agy response".to_string())?;

    let buckets = gemini_group
        .get("buckets")
        .and_then(Value::as_array)
        .ok_or_else(|| "no buckets in Gemini group".to_string())?;

    let session = google_bucket(buckets, "gemini-5h", "5h");
    let weekly = google_bucket(buckets, "gemini-weekly", "weekly");
    if session.is_none() && weekly.is_none() {
        return Err("no Gemini limits".into());
    }

    Ok(ProviderUsage {
        session,
        weekly,
        plan: None,
    })
}

fn google_bucket(buckets: &[Value], id: &str, window: &str) -> Option<Limit> {
    let b = buckets
        .iter()
        .find(|b| b.get("id").and_then(Value::as_str) == Some(id))
        .or_else(|| {
            buckets
                .iter()
                .find(|b| b.get("window").and_then(Value::as_str) == Some(window))
        })?;
    if b.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let rem = b
        .get("remaining_fraction")
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())?;
    let used = ((1.0 - rem) * 100.0).clamp(0.0, 100.0);
    // Antigravity returns 1970-01-01T00:00:00Z when a window is inactive (0% used).
    let resets_at = b
        .get("reset_time")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339)
        .filter(|&t| t > 86_400);
    Some(Limit {
        percent_used: used,
        resets_at,
    })
}

/// Parses `https://chatgpt.com/backend-api/wham/usage`.
/// Classifies windows by `limit_window_seconds` (18000 = 5h, 604800 = 7d) because plans such
/// as `prolite` / `pro` may expose only a weekly window in `primary_window` with `secondary_window: null`.
pub fn parse_chatgpt_usage(body: &str, now: i64) -> Result<ProviderUsage, String> {
    let v: Value = serde_json::from_str(body).map_err(|e| format!("bad chatgpt json: {e}"))?;
    let rl = v
        .get("rate_limit")
        .filter(|o| o.is_object())
        .ok_or_else(|| "no rate_limit in response".to_string())?;

    let mut session: Option<Limit> = None;
    let mut weekly: Option<Limit> = None;

    for (key, is_secondary) in [("primary_window", false), ("secondary_window", true)] {
        let Some(w) = rl.get(key).filter(|o| o.is_object()) else {
            continue;
        };
        let Some(pct) = w
            .get("used_percent")
            .and_then(Value::as_f64)
            .filter(|f| f.is_finite())
        else {
            continue;
        };
        let resets_at = w
            .get("reset_at")
            .and_then(Value::as_i64)
            .filter(|&t| t > 86_400)
            .or_else(|| {
                w.get("reset_after_seconds")
                    .and_then(Value::as_i64)
                    .filter(|&s| s >= 0)
                    .map(|s| now + s)
            });
        let limit = Limit {
            percent_used: pct.clamp(0.0, 100.0),
            resets_at,
        };
        match w.get("limit_window_seconds").and_then(Value::as_i64) {
            Some(secs) if secs <= 86_400 => session = Some(limit),
            Some(secs) if secs > 86_400 => weekly = Some(limit),
            None if is_secondary => weekly = Some(limit),
            None => session = Some(limit),
            _ => {}
        }
    }

    if session.is_none() && weekly.is_none() {
        // Endpoint can return null windows before any request is logged in the current period.
        session = Some(Limit {
            percent_used: 0.0,
            resets_at: None,
        });
    }

    let plan = v
        .get("plan_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok(ProviderUsage {
        session,
        weekly,
        plan,
    })
}

fn truncate_err(s: &str) -> String {
    let first = s.lines().next().unwrap_or(s).trim();
    if first.chars().count() <= 48 {
        first.to_string()
    } else {
        let mut out: String = first.chars().take(47).collect();
        out.push('…');
        out
    }
}

/// Minimal RFC 3339 -> unix seconds ("2026-10-31T21:59:59.859430+00:00", "...Z").
pub fn parse_rfc3339(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let n = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (
        n(0..4)?,
        n(5..7)?,
        n(8..10)?,
        n(11..13)?,
        n(14..16)?,
        n(17..19)?,
    );
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest.as_bytes().first() {
        None | Some(b'Z') | Some(b'z') => 0,
        Some(&sign @ (b'+' | b'-')) => {
            let oh: i64 = rest.get(1..3)?.parse().ok()?;
            let om: i64 = if rest.as_bytes().get(3) == Some(&b':') {
                rest.get(4..6)?.parse().ok()?
            } else {
                rest.get(3..5).and_then(|x| x.parse().ok()).unwrap_or(0)
            };
            let o = oh * 3600 + om * 60;
            if sign == b'+' {
                o
            } else {
                -o
            }
        }
        _ => return None,
    };
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se - offset)
}

/// Howard Hinnant's days_from_civil.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Compact human-readable countdown for the taskbar ("4d20h", "3h24m", "42m", "<1m").
pub fn format_remaining(secs: i64) -> String {
    if secs <= 0 {
        return "now".into();
    }
    if secs < 60 {
        return "<1m".into();
    }
    let mins_total = (secs + 30) / 60;
    let days = mins_total / 1440;
    let hours = (mins_total % 1440) / 60;
    let mins = mins_total % 60;

    if days > 0 {
        if hours > 0 {
            format!("{days}d{hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h{mins:02}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{mins}m")
    }
}

/// Text on the right of a bar: "51% · 3h24m" or "0%" (when no active reset timer).
pub fn format_limit(l: &Limit, now: i64, mode: DisplayMode) -> String {
    let pct = l.displayed_percent(mode).round() as i32;
    match l.resets_at {
        Some(t) => format!("{pct}% · {}", format_remaining(t - now)),
        None => format!("{pct}%"),
    }
}

/// Age text for tooltips ("just now", "2m ago", "1h ago").
pub fn format_age(secs: i64) -> String {
    let secs = secs.max(0);
    if secs < 45 {
        "just now".into()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h{}m ago", secs / 3600, (secs % 3600) / 60)
    }
}

/// How full each of the `SEGMENTS` segments is (0.0..=1.0).
pub fn segment_fills(percent: f64) -> [f64; SEGMENTS] {
    let filled = (percent / 100.0 * SEGMENTS as f64).clamp(0.0, SEGMENTS as f64);
    let mut out = [0.0; SEGMENTS];
    for (i, f) in out.iter_mut().enumerate() {
        *f = (filled - i as f64).clamp(0.0, 1.0);
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Normal,
    Warn,
    Critical,
}

/// Always based on % USED so warning/critical colors stay meaningful regardless of display mode.
pub fn level(percent_used: f64) -> Level {
    if percent_used >= 90.0 {
        Level::Critical
    } else if percent_used >= 70.0 {
        Level::Warn
    } else {
        Level::Normal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_variants() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_rfc3339("2026-10-31T21:59:59.859430+00:00"),
            Some(1793483999)
        );
        assert_eq!(parse_rfc3339("2026-10-31T23:59:59+02:00"), Some(1793483999));
        assert_eq!(parse_rfc3339("2026-10-31T23:59:59+0200"), Some(1793483999));
        assert_eq!(parse_rfc3339("garbage"), None);
    }

    #[test]
    fn remaining_formatting() {
        assert_eq!(format_remaining(-5), "now");
        assert_eq!(format_remaining(0), "now");
        assert_eq!(format_remaining(35), "<1m");
        assert_eq!(format_remaining(59 * 60), "59m");
        assert_eq!(format_remaining(3 * 3600), "3h");
        assert_eq!(format_remaining(3 * 3600 + 24 * 60), "3h24m");
        assert_eq!(format_remaining(4 * 86400 + 20 * 3600), "4d20h");
        assert_eq!(format_remaining(6 * 86400), "6d");
    }

    #[test]
    fn fills_and_levels() {
        let f = segment_fills(36.0);
        assert_eq!(f[..3], [1.0, 1.0, 1.0]);
        assert!((f[3] - 0.6).abs() < 1e-9);
        assert_eq!(f[4..], [0.0; 6]);
        assert_eq!(segment_fills(150.0), [1.0; SEGMENTS]);
        assert_eq!(segment_fills(-3.0), [0.0; SEGMENTS]);

        assert_eq!(level(69.9), Level::Normal);
        assert_eq!(level(70.0), Level::Warn);
        assert_eq!(level(90.0), Level::Critical);
    }

    #[test]
    fn claude_usage_parsing() {
        let a = r#"{"five_hour":{"utilization":51.0,"resets_at":"2026-11-28T18:30:00.738038+00:00"},
                    "seven_day":{"utilization":9.0,"resets_at":null}}"#;
        let u = parse_claude_usage(a).unwrap();
        assert_eq!(u.session.unwrap().percent_used, 51.0);
        assert!(u.session.unwrap().resets_at.is_some());
        assert_eq!(u.weekly.unwrap().percent_used, 9.0);
        assert_eq!(u.weekly.unwrap().resets_at, None);

        let b = r#"{"limits":[{"kind":"session","percent":25,"resets_at":"2026-10-31T21:59:59Z"},
                              {"kind":"weekly_all","percent":3,"resets_at":"2026-11-01T10:59:59Z"}]}"#;
        let u = parse_claude_usage(b).unwrap();
        assert_eq!(
            (u.session.unwrap().percent_used, u.weekly.unwrap().percent_used),
            (25.0, 3.0)
        );
        assert!(parse_claude_usage("{}").is_err());
    }

    #[test]
    fn google_usage_parsing() {
        let sample = r#"{
            "status":"SUCCESS",
            "command":{
                "name":"usage",
                "data":{
                    "groups":[
                        {
                            "name":"Gemini Models",
                            "buckets":[
                                {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.70,"reset_time":"2026-12-03T10:20:43Z"},
                                {"id":"gemini-5h","window":"5h","remaining_fraction":0.92,"reset_time":"2026-11-28T18:58:07Z"}
                            ]
                        },
                        {
                            "name":"Claude and GPT models",
                            "buckets":[
                                {"id":"3p-weekly","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
                                {"id":"3p-5h","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let u = parse_google_usage(sample).unwrap();
        assert!((u.session.unwrap().percent_used - 8.0).abs() < 1e-6);
        assert!((u.weekly.unwrap().percent_used - 30.0).abs() < 1e-6);
        assert!(u.session.unwrap().resets_at.is_some());
        assert!(u.weekly.unwrap().resets_at.is_some());
        assert!(
            (u.session.unwrap().displayed_percent(DisplayMode::Remaining) - 92.0).abs() < 1e-6
        );
    }

    #[test]
    fn google_epoch_reset_is_none() {
        let sample = r#"{
            "status":"SUCCESS",
            "command":{"data":{"groups":[{"name":"Gemini Models","buckets":[
                {"id":"gemini-weekly","window":"weekly","remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00Z"},
                {"id":"gemini-5h","window":"5h","remaining_fraction":1.0,"reset_time":"1970-01-01T00:00:00Z"}
            ]}]}}
        }"#;
        let u = parse_google_usage(sample).unwrap();
        assert_eq!(u.session.unwrap().percent_used, 0.0);
        assert_eq!(u.session.unwrap().resets_at, None);
        assert_eq!(u.weekly.unwrap().resets_at, None);
    }

    #[test]
    fn chatgpt_prolite_weekly_only_and_dual_window() {
        let prolite = r#"{
            "plan_type":"prolite",
            "rate_limit":{
                "primary_window":{"used_percent":3,"limit_window_seconds":604800,"reset_after_seconds":601181,"reset_at":1797855216},
                "secondary_window":null
            }
        }"#;
        let u = parse_chatgpt_usage(prolite, 1797254035).unwrap();
        assert_eq!(u.session, None);
        assert_eq!(u.weekly.unwrap().percent_used, 3.0);
        assert_eq!(u.weekly.unwrap().resets_at, Some(1797855216));
        assert_eq!(u.plan.as_deref(), Some("prolite"));

        let plus = r#"{
            "plan_type":"plus",
            "rate_limit":{
                "primary_window":{"used_percent":42,"limit_window_seconds":18000,"reset_at":1797270000},
                "secondary_window":{"used_percent":18,"limit_window_seconds":604800,"reset_at":1797855000}
            }
        }"#;
        let u2 = parse_chatgpt_usage(plus, 1797254035).unwrap();
        assert_eq!(u2.session.unwrap().percent_used, 42.0);
        assert_eq!(u2.weekly.unwrap().percent_used, 18.0);
    }

    #[test]
    fn credentials_parsing() {
        let c = parse_claude_credentials(
            r#"{"claudeAiOauth":{"accessToken":"tok","expiresAt":123}}"#,
        )
        .unwrap();
        assert_eq!((c.access_token.as_str(), c.expires_at_ms), ("tok", Some(123)));
        assert!(parse_claude_credentials("{}").is_err());

        let g = parse_chatgpt_credentials(
            r#"{"tokens":{"access_token":"at","account_id":"acc1"}}"#,
        )
        .unwrap();
        assert_eq!(g.access_token, "at");
        assert_eq!(g.account_id.as_deref(), Some("acc1"));
        assert!(parse_chatgpt_credentials(r#"{"OPENAI_API_KEY":"sk-x"}"#).is_err());
    }
}
