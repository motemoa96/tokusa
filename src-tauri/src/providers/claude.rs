//! The limits of Claude, from one of two sources. The status line of the user passes them on in a
//! small file: reading that starts nothing and asks nobody. Or the official CLI is run for one
//! command of its own, `/usage`, and its answer is read as a stream of events. Of those events only
//! the fields named here are looked at, and nothing else of them is kept.

use chrono::DateTime;
use serde_json::{Map, Value};
use tokusa_lib::claude_limits::{FileError, Limit, LimitsFile};
use tokusa_lib::settings_file::Unique;

use crate::models::{
    FetchError, Observation, Presence, UsageWindow, WindowAvailability, WindowKind,
};

/// A process of its own, which joins no session. With one turn at most and without tools.
pub const ARGS: &str = concat!(
    r#"-p "/usage" --output-format stream-json --verbose --safe-mode --no-session-persistence "#,
    r#"--strict-mcp-config --tools "" --permission-prompts none --max-turns 1"#,
);

/// Which of the three events is expected next.
#[derive(Default, Clone, Copy, PartialEq)]
enum Next {
    #[default]
    Init,
    Report,
    Result,
    Nothing,
}

/// One limit as it was told: how much is used, and when it resets.
type Told = (WindowKind, f64, Option<i64>);

/// The events of one run. An answer needs all three, each once and in this order. Whatever else is
/// only told by the way is passed over, but nothing that means an error, a tool or a question.
#[derive(Default)]
pub struct Stream {
    next: Next,
    told: Vec<Told>,
}

const STRANGE: FetchError = FetchError::UnsupportedResponse;

impl Stream {
    pub fn push_line(&mut self, line: &[u8]) -> Result<(), FetchError> {
        let text = std::str::from_utf8(line).map_err(|_| FetchError::InvalidData)?;
        // No name may come twice, so that nothing depends on which of them counts.
        let Unique(event) = serde_json::from_str(text).map_err(|e| match e.is_data() {
            true => STRANGE,
            false => FetchError::InvalidData,
        })?;
        let event = event.as_object().ok_or(STRANGE)?;
        let kind = event.get("type").and_then(Value::as_str).ok_or(STRANGE)?;
        let subtype = event.get("subtype").and_then(Value::as_str);
        if is_refused(event, kind, subtype) {
            return Err(STRANGE);
        }
        self.next = match (kind, subtype, self.next) {
            ("system", Some("init"), Next::Init) => Next::Report,
            ("assistant", _, Next::Report) => {
                match event.get("error").filter(|error| !error.is_null()) {
                    Some(error) if error == "authentication_failed" => {
                        return Err(FetchError::AuthRequired)
                    }
                    // Of the server, and over sooner or later.
                    Some(Value::String(error))
                        if ["rate_limit", "overloaded", "server_error"]
                            .contains(&error.as_str()) =>
                    {
                        return Err(FetchError::Unavailable)
                    }
                    Some(_) => return Err(STRANGE),
                    None => self.told = read_report(event.get("usage_report"))?,
                }
                Next::Result
            }
            ("result", _, Next::Nothing) => return Err(STRANGE),
            ("result", subtype, next) => match (subtype, event.get("is_error"), next) {
                // The request behind it failed, whatever else the result says.
                _ if has_api_error(event)? => return Err(FetchError::Unavailable),
                (Some("success"), Some(Value::Bool(false)), Next::Result) => Next::Nothing,
                (Some("success"), Some(Value::Bool(true)), _) => {
                    return Err(FetchError::Unavailable)
                }
                (Some("success") | None, ..) => return Err(STRANGE),
                (Some(_), ..) => return Err(FetchError::Unavailable),
            },
            ("system", Some("init"), _) | ("assistant", ..) => return Err(STRANGE),
            (_, _, next) => next,
        };
        Ok(())
    }

    /// Only once the program and all it started have ended well.
    pub fn finish(self, now_ms: i64) -> Result<Observation, FetchError> {
        if self.next != Next::Nothing {
            return Err(STRANGE);
        }
        if self.told.is_empty() {
            return Err(FetchError::LimitsUnavailable);
        }
        let (mut windows, mut availability) = (Vec::new(), WindowAvailability::default());
        for &(kind, used_percent, reset_at_ms) in &self.told {
            match kind {
                WindowKind::FiveHour => availability.five_hour = Presence::Present,
                WindowKind::Weekly => availability.weekly = Presence::Present,
            }
            // A window that has reset is over, not wrong.
            if reset_at_ms.is_none_or(|at| at > now_ms) {
                let window = UsageWindow {
                    used_percent,
                    reset_at_ms,
                    group: None,
                };
                windows.push((kind, window.checked(kind, now_ms).ok_or(STRANGE)?));
            }
        }
        let seen = Observation {
            availability,
            ..Observation::new(&windows, Some(now_ms), now_ms)?
        };
        Ok(seen.complete())
    }
}

const REPORT: &str = "usage_report";

/// Events that mean an error, a question that somebody would have to answer, a tool, another agent
/// or a user. By their whole names, as new ones that only tell something may come at any time.
const REFUSED: [&str; 10] = [
    "error",
    "control_request",
    "control_response",
    "control_cancel_request",
    "permission_request",
    "tool_use",
    "tool_result",
    "tool_progress",
    "tool_use_summary",
    "user",
];
/// The same among those of the system.
const REFUSED_OF_SYSTEM: [&str; 6] = [
    "control_request_progress",
    "permission_denied",
    "task_started",
    "task_progress",
    "task_updated",
    "task_notification",
];

/// What a model has used, at the places that the documentation has for it. Fields next to these are
/// not looked at: https://code.claude.com/docs/en/agent-sdk/typescript.md#modelusage
const OF_TURN: [&str; 4] = [
    "input_tokens",
    "output_tokens",
    "cache_creation_input_tokens",
    "cache_read_input_tokens",
];
const OF_MODEL: [&str; 7] = [
    "inputTokens",
    "outputTokens",
    "thinkingTokens",
    "cacheReadInputTokens",
    "cacheCreationInputTokens",
    "webSearchRequests",
    "costUSD",
];

/// Whether an event means that something else goes on than telling the limits. Only the places named
/// here are looked at, and nothing in an event that is not known.
fn is_refused(event: &Map<String, Value>, kind: &str, subtype: Option<&str>) -> bool {
    let is_there = |name: &str| event.get(name).is_some_and(|value| !value.is_null());
    match kind {
        "assistant" => {
            let session = event.get(REPORT).and_then(|report| report.get("session"));
            // Next to the one that belongs here.
            let reports: usize = event.values().map(count_reports).sum();
            is_there("parent_tool_use_id")
                || is_there("agent_id")
                || event.get("message").is_some_and(has_tool)
                || reports > 0
                || is_used(session, &["total_cost_usd"])
                || are_models_used(session.and_then(|session| session.get("model_usage")))
        }
        _ if event.contains_key(REPORT) => true,
        "result" => {
            is_any_used(event, &["num_turns", "total_cost_usd"])
                || is_used(event.get("usage"), &OF_TURN)
                || are_models_used(event.get("modelUsage"))
        }
        "system" => subtype.is_some_and(|subtype| REFUSED_OF_SYSTEM.contains(&subtype)),
        _ => REFUSED.contains(&kind),
    }
}

/// Whether a result tells the status of a failed request.
fn has_api_error(result: &Map<String, Value>) -> Result<bool, FetchError> {
    match result.get("api_error_status") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Number(_)) => Ok(true),
        Some(_) => Err(STRANGE),
    }
}

/// Whether any of these is there and not the number zero.
fn is_any_used(fields: &Map<String, Value>, names: &[&str]) -> bool {
    let is_used = |value: &Value| value.as_f64() != Some(0.0);
    names
        .iter()
        .any(|name| fields.get(*name).is_some_and(is_used))
}

/// The same for what they are in, if that is there. It has to be an object.
fn is_used(value: Option<&Value>, names: &[&str]) -> bool {
    let is_used = |value: &Value| {
        let fields = value.as_object();
        fields.is_none_or(|fields| is_any_used(fields, names))
    };
    value.is_some_and(is_used)
}

/// The same for the entries of all models.
fn are_models_used(models: Option<&Value>) -> bool {
    let is_used = |models: &Value| {
        let models = models.as_object();
        models.is_none_or(|all| all.values().any(|one| is_used(Some(one), &OF_MODEL)))
    };
    models.is_some_and(is_used)
}

/// Whether one of the blocks of a message is that of a tool.
fn has_tool(message: &Value) -> bool {
    let blocks = message.get("content").and_then(Value::as_array);
    let is_tool = |block: &Value| {
        let kind = block.get("type").and_then(Value::as_str);
        kind.is_some_and(|kind| kind.contains("tool"))
    };
    blocks.is_some_and(|blocks| blocks.iter().any(is_tool))
}

fn count_reports(value: &Value) -> usize {
    match value {
        Value::Array(values) => values.iter().map(count_reports).sum(),
        Value::Object(fields) => {
            let here = usize::from(fields.contains_key(REPORT));
            here + fields.values().map(count_reports).sum::<usize>()
        }
        _ => 0,
    }
}

/// The limits for everything together. Empty if the report is fine but has none of these.
fn read_report(report: Option<&Value>) -> Result<Vec<Told>, FetchError> {
    let field = |value: Option<&Value>, name: &str| {
        let fields = value.and_then(Value::as_object).ok_or(STRANGE)?;
        fields.get(name).cloned().ok_or(STRANGE)
    };
    let rate_limits = field(report, "rate_limits")?;
    if rate_limits.is_null() {
        return Ok(Vec::new());
    }
    let limits = match field(Some(&rate_limits), "limits")? {
        Value::Null => return Ok(Vec::new()),
        Value::Array(limits) => limits,
        _ => return Err(STRANGE),
    };
    let (mut told, mut unknown): (Vec<Told>, _) = (Vec::new(), false);
    for limit in &limits {
        let kind = field(Some(limit), "kind")?;
        let kind = match kind.as_str().ok_or(STRANGE)? {
            "session" => WindowKind::FiveHour,
            "weekly_all" => WindowKind::Weekly,
            "weekly_scoped" => continue,
            _ => {
                unknown = true;
                continue;
            }
        };
        match field(Some(limit), "scope")? {
            Value::Null => {}
            // Only for one model or one place to use it.
            Value::Object(_) => continue,
            _ => return Err(STRANGE),
        }
        let used = field(Some(limit), "percent")?.as_f64().ok_or(STRANGE)?;
        let reset_at_ms = match field(Some(limit), "resets_at")? {
            Value::Null => None,
            Value::String(text) => {
                let at = DateTime::parse_from_rfc3339(&text).map_err(|_| STRANGE)?;
                Some(at.timestamp_millis())
            }
            _ => return Err(STRANGE),
        };
        let again = told.iter().any(|(other, ..)| *other == kind);
        if again || !(0.0..=100.0).contains(&used) {
            return Err(STRANGE);
        }
        told.push((kind, used, reset_at_ms));
    }
    if told.is_empty() && unknown {
        return Err(STRANGE);
    }
    Ok(told)
}

/// An observation without windows means: connected, but nothing usable was received yet. Its time
/// is that of the last input with these numbers, not that of the last change.
pub fn read(file: &LimitsFile, now_ms: i64) -> Result<Observation, FetchError> {
    let waiting = Observation::default();
    let (limits, received_at_ms) = match file.read_received() {
        Ok(Some(received)) => received,
        Ok(None) => return Ok(waiting),
        Err(FileError::Damaged) => return Err(FetchError::InvalidData),
        Err(FileError::Shared) => return Err(FetchError::Withheld),
        Err(FileError::Refused) => return Err(FetchError::EnvironmentUnsupported),
        Err(_) => return Err(FetchError::Unavailable),
    };
    if received_at_ms > now_ms {
        // The clock was set back. The next value replaces this one, but it is not the first. Its
        // time goes along, so that it is no news later. Nobody is shown a time in the future.
        let presence =
            |limit: Option<Limit>| limit.map_or(Presence::Unknown, |_| Presence::Present);
        return Ok(Observation {
            availability: WindowAvailability {
                five_hour: presence(limits.five_hour),
                weekly: presence(limits.seven_day),
            },
            observed_at_ms: Some(received_at_ms),
            ..waiting
        });
    }
    // A window that has reset is over, not wrong.
    let window = |kind, limit: Option<Limit>| {
        let limit = limit.filter(|limit| limit.resets_at_ms() > now_ms)?;
        let window = UsageWindow {
            used_percent: limit.used_pct,
            reset_at_ms: Some(limit.resets_at_ms()),
            group: None,
        };
        Some((kind, window))
    };
    let windows: Vec<_> = [
        window(WindowKind::FiveHour, limits.five_hour),
        window(WindowKind::Weekly, limits.seven_day),
    ]
    .into_iter()
    .flatten()
    .collect();
    let observed_at_ms = Some(received_at_ms);
    let seen = if windows.is_empty() {
        Observation {
            observed_at_ms,
            ..waiting
        }
    } else {
        Observation::new(&windows, observed_at_ms, now_ms)?
    };
    // What the file has counts, also after it has reset.
    let presence = |limit: Option<Limit>| match limit {
        Some(_) => Presence::Present,
        None => Presence::Absent,
    };
    Ok(Observation {
        availability: WindowAvailability {
            five_hour: presence(limits.five_hour),
            weekly: presence(limits.seven_day),
        },
        ..seen
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use tokusa_lib::claude_limits::now_ms;

    const HOUR: i64 = 3_600_000;

    #[test]
    fn numbers_of_the_file_become_an_observation() {
        let folder =
            std::env::temp_dir().join(format!("tokusa-test-{}-claude-read", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let folder =
            tokusa_lib::local_paths::plain_path(&fs::canonicalize(folder).unwrap()).unwrap();
        let file = LimitsFile::new(folder.join("tokusa"));
        let now = now_ms() / 1000 * 1000;
        let read = |at| super::read(&file, at);
        assert_eq!(read(now), Err(FetchError::Unavailable), "no file");
        file.connect(now).unwrap();
        let waiting = Observation::default();
        assert_eq!(read(now), Ok(waiting));

        let path = folder.join(r"tokusa\claude-limits.json");
        let write = |five_hour: i64, seven_day: i64| {
            let text = format!(
                r#"{{"fiveHourUsedPct":12.34,"fiveHourResetsAtSec":{},"sevenDayUsedPct":100,"sevenDayResetsAtSec":{},"observedAtMs":{now}}}"#,
                (now + five_hour) / 1000,
                (now + seven_day) / 1000,
            );
            fs::write(&path, text).unwrap();
        };
        write(HOUR, 24 * HOUR);
        let both = read(now + 1).unwrap();
        assert_eq!(both.observed_at_ms, Some(now));
        assert_eq!(both.five_hour.unwrap().used_percent, 12.34);
        assert_eq!(both.weekly.unwrap().reset_at_ms, Some(now + 24 * HOUR));
        // Windows end one by one. That is not an error, and the time stays known.
        let later = read(now + HOUR).unwrap();
        assert!(later.five_hour.is_none() && later.weekly.is_some());
        let over = read(now + 24 * HOUR).unwrap();
        assert_eq!((over.five_hour, over.weekly), (None, None));
        assert_eq!(over.observed_at_ms, Some(now));
        let present = WindowAvailability {
            five_hour: Presence::Present,
            weekly: Presence::Present,
        };
        for seen in [both, later, over] {
            assert_eq!(
                seen.availability, present,
                "a window that is over was there"
            );
        }
        // Received in the future: the clock was set back.
        let back = read(now - 1).unwrap();
        assert_eq!(back.availability, present, "it is not the first value");
        assert_eq!((back.five_hour, back.weekly), (None, None));
        assert_eq!(back.observed_at_ms, Some(now), "known, for the next look");
        // The same numbers came again: their time is the one that counts.
        let again = |last: i64| {
            let text = format!(
                r#"{{"fiveHourUsedPct":1,"fiveHourResetsAtSec":{},"observedAtMs":{now},"lastReceivedAtMs":{last}}}"#,
                (now + HOUR) / 1000
            );
            fs::write(&path, text).unwrap();
        };
        again(now + 9000);
        for at in [now + 9000, now + 9001, now + HOUR - 1] {
            assert_eq!(read(at).unwrap().observed_at_ms, Some(now + 9000));
        }
        let over = read(now + HOUR).unwrap();
        assert_eq!(
            (over.observed_at_ms, over.five_hour),
            (Some(now + 9000), None)
        );
        // Its first time has passed, but the last one is in the future.
        let back = read(now + 8999).unwrap();
        assert_eq!(
            (back.observed_at_ms, back.five_hour),
            (Some(now + 9000), None)
        );
        assert_eq!(back.availability.five_hour, Presence::Present);
        // Only one of them was ever received.
        let one = format!(
            r#"{{"sevenDayUsedPct":100,"sevenDayResetsAtSec":{},"observedAtMs":{now}}}"#,
            (now + HOUR) / 1000
        );
        fs::write(&path, one).unwrap();
        let one = read(now).unwrap().availability;
        assert_eq!(
            (one.five_hour, one.weekly),
            (Presence::Absent, Presence::Present)
        );
        // Longer than such a window can be, for example milliseconds taken for seconds.
        write(1000 * HOUR, 9999 * HOUR);
        assert_eq!(read(now), Err(FetchError::InvalidData));
        fs::write(&path, r#"{"plan":"MARK"}"#).unwrap();
        assert_eq!(read(now), Err(FetchError::InvalidData));
        fs::remove_dir_all(folder).unwrap();
    }
    fn report(limits: Value) -> Value {
        json!({ "session": { "total_cost_usd": 0, "model_usage": {} },
            "rate_limits": { "limits": limits, "extra_usage": { "used_credits": 7 } } })
    }
    fn row(kind: &str, percent: Value, resets_at: Value) -> Value {
        json!({ "kind": kind, "group": "x", "percent": percent, "resets_at": resets_at,
            "scope": null, "severity": "normal", "is_active": true })
    }
    /// The time that `NOW` stands for is 2030-01-01T00:00:00Z.
    const NOW: i64 = 1_893_456_000_000;
    fn limits() -> Value {
        json!([
            row("session", json!(12), json!("2030-01-01T02:00:00+00:00")),
            row("weekly_all", json!(23.5), json!("2030-01-03T09:00:00+09:00")),
            { "kind": "weekly_scoped", "percent": 99, "scope": { "model": { "display_name": "MARK" } } },
        ])
    }
    fn events(limits: Value) -> Vec<Value> {
        vec![
            json!({ "type": "system", "subtype": "init", "session_id": "MARK", "cwd": "C:\\Users\\MARK",
                "tools": ["Bash"], "permissionMode": "default", "model": "MARK" }),
            json!({ "type": "assistant", "parent_tool_use_id": null, "error": null,
                "message": { "model": "MARK", "content": [{ "type": "text", "text": "tool_use control_request" }],
                    "usage": { "input_tokens": 0, "output_tokens": 0, "service_tier": "standard" } },
                "usage_report": report(limits) }),
            json!({ "type": "result", "subtype": "success", "is_error": false, "num_turns": 0,
                "total_cost_usd": 0, "result": "MARK 77%", "permission_denials": [],
                "usage": { "input_tokens": 0 }, "modelUsage": {} }),
        ]
    }
    fn receive(events: &[Value]) -> Result<Observation, FetchError> {
        let mut stream = Stream::default();
        for event in events {
            stream.push_line(event.to_string().as_bytes())?;
        }
        stream.finish(NOW)
    }
    fn told(limits: Value) -> Result<Observation, FetchError> {
        receive(&events(limits))
    }

    #[test]
    fn the_answer_of_the_cli_becomes_an_observation() {
        let seen = told(limits()).unwrap();
        let (short, long) = (seen.five_hour.unwrap(), seen.weekly.unwrap());
        assert_eq!((short.used_percent, long.used_percent), (12.0, 23.5));
        assert_eq!(short.reset_at_ms, Some(NOW + 2 * HOUR));
        assert_eq!(long.reset_at_ms, Some(NOW + 48 * HOUR), "another time zone");
        assert_eq!(seen.observed_at_ms, Some(NOW), "when it was received");
        assert!(!format!("{seen:?}").contains("MARK"));
        // Their order says nothing.
        let mut turned = limits();
        turned.as_array_mut().unwrap().reverse();
        assert_eq!(told(turned), Ok(seen));

        for percent in [json!(0), json!(0.5), json!(100)] {
            for resets_at in [json!("2030-01-01T04:59:59Z"), Value::Null] {
                let one = told(json!([row("session", percent.clone(), resets_at.clone())]));
                let one = one.unwrap();
                assert_eq!(
                    json!(one.five_hour.unwrap().used_percent).as_f64(),
                    percent.as_f64()
                );
                assert_eq!(
                    one.five_hour.unwrap().reset_at_ms.is_none(),
                    resets_at.is_null()
                );
                assert_eq!(one.weekly, None);
                let there = (one.availability.five_hour, one.availability.weekly);
                assert_eq!(there, (Presence::Present, Presence::Absent));
            }
        }
        // One that is over is not shown, and it takes nothing away from the other one.
        let over = json!("2030-01-01T00:00:00Z");
        let mut half = limits();
        half[0]["resets_at"] = over.clone();
        let half = told(half).unwrap();
        assert!(half.five_hour.is_none() && half.weekly.is_some());
        assert_eq!(half.availability.five_hour, Presence::Present);
        assert_eq!(
            told(json!([row("session", json!(5), over)])),
            Err(FetchError::NoData)
        );
    }

    #[test]
    fn what_is_missing_is_told_apart_from_what_is_strange() {
        let none = Err(FetchError::LimitsUnavailable);
        let strange = Err(FetchError::UnsupportedResponse);
        assert_eq!(told(Value::Null), none);
        assert_eq!(told(json!([])), none);
        assert_eq!(told(json!([limits()[2]])), none);
        let changed = |change: &dyn Fn(&mut Value)| {
            let mut all = events(limits());
            change(&mut all[1]["usage_report"]);
            receive(&all)
        };
        assert_eq!(changed(&|report| report["rate_limits"] = Value::Null), none);
        type Change = Box<dyn Fn(&mut Value)>;
        let row_with = |key: &'static str, value: Value| -> Change {
            Box::new(move |report| report["rate_limits"]["limits"][0][key] = value.clone())
        };
        let row_without = |key: &'static str| -> Change {
            Box::new(move |report| {
                let row = &mut report["rate_limits"]["limits"][0];
                row.as_object_mut().unwrap().remove(key);
            })
        };
        let bad: Vec<Change> = vec![
            Box::new(|report| *report = Value::Null),
            Box::new(|report| *report = json!({ "session": {} })),
            Box::new(|report| report["rate_limits"] = json!({ "extra_usage": null })),
            Box::new(|report| report["rate_limits"] = json!([])),
            Box::new(|report| report["rate_limits"]["limits"] = json!({})),
            Box::new(|report| report["rate_limits"]["limits"] = json!(["session"])),
            Box::new(|report| {
                let unknown = row("monthly", json!(1), Value::Null);
                report["rate_limits"]["limits"] = json!([unknown]);
            }),
            Box::new(|report| {
                let limits = report["rate_limits"]["limits"].as_array_mut().unwrap();
                limits.push(row("session", json!(1), Value::Null));
            }),
            row_without("scope"),
            row_without("percent"),
            row_without("resets_at"),
            row_without("kind"),
            row_with("scope", json!("all")),
            row_with("percent", json!("12")),
            row_with("percent", json!(-0.1)),
            row_with("percent", json!(100.1)),
            row_with("percent", Value::Null),
            // Without a time zone, in seconds, and much too far away.
            row_with("resets_at", json!("2030-01-01T02:00:00")),
            row_with("resets_at", json!(1_893_463_200)),
            row_with("resets_at", json!("2030-01-02T02:00:00Z")),
            row_with("resets_at", json!("")),
        ];
        for (i, change) in bad.iter().enumerate() {
            assert_eq!(changed(change), strange, "{i}");
        }
        // Next to a known limit, an unknown one is no reason to refuse the answer.
        let more = |report: &mut Value| {
            let limits = report["rate_limits"]["limits"].as_array_mut().unwrap();
            limits.push(json!({ "kind": "monthly" }));
        };
        assert_eq!(changed(&more), told(limits()));
        // A limit for one model or one place only is none for everything.
        let mut scoped = limits();
        scoped[0]["scope"] = json!({ "surface": { "display_name": "MARK" } });
        assert!(told(scoped).unwrap().five_hour.is_none());
    }

    /// The good events with one more in between, at each of the four places.
    fn with_news(event: &Value) -> Vec<Result<Observation, FetchError>> {
        let insert = |at: usize| {
            let mut all = events(limits());
            all.insert(at, event.clone());
            receive(&all)
        };
        (0..=3).map(insert).collect()
    }
    /// The good events with one value put at a place in one of them. None takes it away.
    fn with_value(i: usize, path: &str, value: Option<Value>) -> Result<Observation, FetchError> {
        let mut all = events(limits());
        let (parents, last) = path.rsplit_once('.').unwrap_or(("", path));
        let mut place = &mut all[i];
        for key in parents.split('.').filter(|key| !key.is_empty()) {
            place = &mut place[key];
            if place.is_null() {
                *place = json!({});
            }
        }
        match value {
            Some(value) => place[last] = value,
            None => {
                if let Some(fields) = place.as_object_mut() {
                    fields.remove(last);
                }
            }
        }
        receive(&all)
    }

    #[test]
    fn only_harmless_news_may_come_in_between() {
        // What is in them is not looked at, whatever it looks like.
        let news = [
            json!({ "type": "system", "subtype": "ui_invalidate", "x": "MARK" }),
            json!({ "type": "system", "subtype": "not_known_yet", "data": ["MARK"] }),
            json!({ "type": "system", "subtype": "model_catalog_ready" }),
            json!({ "type": "system", "subtype": "tool_catalog_ready" }),
            json!({ "type": "system", "subtype": "not_known_yet", "num_turns": 1 }),
            json!({ "type": "system", "subtype": "not_known_yet", "is_error": true }),
            json!({ "type": "system", "subtype": "hook_response", "outcome": "error" }),
            json!({ "type": "system", "subtype": "plugin_install", "status": "failed", "error": "MARK" }),
            json!({ "type": "system", "subtype": "files_persisted", "failed": [{ "error": "MARK" }] }),
            json!({ "type": "system", "subtype": 5 }),
            json!({ "type": "system" }),
            json!({ "type": "rate_limit_event", "rate_limit_info": { "utilization": 5 } }),
            json!({ "type": "not_known_yet", "message": { "content": "tool_use" } }),
            json!({ "type": "not_known_yet", "message": { "content": [{ "type": "tool_use" }] } }),
            json!({ "type": "not_known_yet", "num_turns": 1, "total_cost_usd": "2" }),
            json!({ "type": "not_known_yet", "usage": { "output_tokens": 1 } }),
            json!({ "type": "not_known_yet", "modelUsage": { "m": { "costUSD": 0.1 } } }),
            json!({ "type": "not_known_yet", "error": { "type": "error" }, "tool_use_id": "MARK" }),
            json!({ "type": "not_known_yet", "data": [{ "usage_report": 1 }] }),
        ];
        for event in &news {
            for seen in with_news(event) {
                assert_eq!(seen, told(limits()), "{event}");
            }
        }
        for at in 0..=3 {
            let many = news.iter().fold(events(limits()), |mut all, event| {
                all.insert(at, event.clone());
                all
            });
            assert_eq!(receive(&many), told(limits()));
        }
        let refused = [
            json!({ "type": "error", "is_error": true }),
            json!({ "type": "error" }),
            json!({ "type": "control_request", "request": {} }),
            json!({ "type": "control_response" }),
            json!({ "type": "control_cancel_request" }),
            json!({ "type": "permission_request" }),
            json!({ "type": "tool_use" }),
            json!({ "type": "tool_result" }),
            json!({ "type": "tool_progress" }),
            json!({ "type": "tool_use_summary" }),
            json!({ "type": "user", "message": { "content": "MARK" } }),
            json!({ "type": "system", "subtype": "control_request_progress" }),
            json!({ "type": "system", "subtype": "permission_denied" }),
            json!({ "type": "system", "subtype": "task_started" }),
            json!({ "type": "system", "subtype": "task_progress" }),
            json!({ "type": "system", "subtype": "task_updated" }),
            json!({ "type": "system", "subtype": "task_notification" }),
            json!({ "type": "not_known_yet", "usage_report": report(limits()) }),
            json!({ "type": "system", "subtype": "not_known_yet", "usage_report": null }),
            json!({ "type": 5 }),
            json!({ "subtype": "init" }),
            json!(["type"]),
        ];
        for event in &refused {
            for seen in with_news(event) {
                assert_eq!(seen, Err(FetchError::UnsupportedResponse), "{event}");
            }
        }
    }

    #[test]
    fn what_was_used_is_zero_or_missing_where_the_documentation_has_it() {
        const TOKENS: [&str; 4] = [
            "input_tokens",
            "output_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ];
        const OF_MODEL: [&str; 7] = [
            "inputTokens",
            "outputTokens",
            "thinkingTokens",
            "cacheReadInputTokens",
            "cacheCreationInputTokens",
            "webSearchRequests",
            "costUSD",
        ];
        let strange = Err(FetchError::UnsupportedResponse);
        let mut counts = vec![
            (2, "num_turns".to_owned()),
            (2, "total_cost_usd".to_owned()),
            (1, "usage_report.session.total_cost_usd".to_owned()),
        ];
        counts.extend(TOKENS.map(|name| (2, format!("usage.{name}"))));
        counts.extend(OF_MODEL.map(|name| (2, format!("modelUsage.m.{name}"))));
        let of_session = |name| (1, format!("usage_report.session.model_usage.m.{name}"));
        counts.extend(OF_MODEL.map(of_session));
        assert_eq!(counts.len(), 21);
        for (i, path) in &counts {
            for value in [
                "1", "0.0001", "-1", "\"1\"", "\"0\"", "\"\"", "true", "false", "null", "[]", "{}",
                "[0]",
            ] {
                let value: Value = serde_json::from_str(value).unwrap();
                let seen = with_value(*i, path, Some(value.clone()));
                assert_eq!(seen, strange, "{i} {path} {value}");
            }
            for value in [Some(json!(0)), Some(json!(0.0)), None] {
                let seen = with_value(*i, path, value.clone());
                assert_eq!(seen, told(limits()), "{i} {path} {value:?}");
            }
        }
        // What these are in.
        for (i, path) in [
            (2, "usage"),
            (2, "modelUsage"),
            (2, "modelUsage.m"),
            (1, "usage_report.session"),
            (1, "usage_report.session.model_usage"),
            (1, "usage_report.session.model_usage.m"),
        ] {
            for value in [json!("2"), json!(0), json!(true), json!([]), Value::Null] {
                let seen = with_value(i, path, Some(value.clone()));
                assert_eq!(seen, strange, "{i} {path} {value}");
            }
            for value in [Some(json!({})), None] {
                assert_eq!(with_value(i, path, value), told(limits()), "{i} {path}");
            }
        }
        // The second model counts as well.
        let models = json!({ "a": { "inputTokens": 0 }, "b": { "inputTokens": 1 } });
        assert_eq!(with_value(2, "modelUsage", Some(models)), strange);
    }

    #[test]
    fn an_error_of_the_api_passes_and_a_strange_one_does_not() {
        let at = |value| with_value(2, "api_error_status", value);
        for fine in [None, Some(Value::Null)] {
            assert_eq!(at(fine), told(limits()));
        }
        for status in [json!(503), json!(429), json!(401), json!(0)] {
            assert_eq!(at(Some(status)), Err(FetchError::Unavailable));
        }
        for strange in [
            json!("503"),
            json!(""),
            json!(true),
            json!([503]),
            json!({}),
        ] {
            assert_eq!(at(Some(strange)), Err(FetchError::UnsupportedResponse));
        }
        // Next to the other signs of a failure, and before the report.
        let mut failed = events(limits())[2].clone();
        failed["is_error"] = json!(true);
        failed["api_error_status"] = json!(503);
        let init = events(limits())[0].clone();
        assert_eq!(
            receive(&[init.clone(), failed.clone()]),
            Err(FetchError::Unavailable)
        );
        failed["is_error"] = json!(false);
        assert_eq!(receive(&[init, failed]), Err(FetchError::Unavailable));
    }

    #[test]
    fn an_answer_with_an_error_a_tool_or_another_agent_is_none() {
        let strange = Err(FetchError::UnsupportedResponse);
        let at = |path, value| with_value(1, path, Some(value));
        for error in [
            json!("not_known_yet"),
            json!("Rate_limit"),
            json!({}),
            json!(1),
        ] {
            assert_eq!(at("error", error), strange);
        }
        // These come and go. The report next to them is not used.
        for error in ["rate_limit", "overloaded", "server_error"] {
            assert_eq!(at("error", json!(error)), Err(FetchError::Unavailable));
        }
        let login = json!("authentication_failed");
        assert_eq!(at("error", login), Err(FetchError::AuthRequired));
        for key in ["parent_tool_use_id", "agent_id"] {
            assert_eq!(at(key, json!("MARK")), strange, "{key}");
            assert_eq!(at(key, Value::Null), told(limits()), "{key}");
        }
        for kind in ["tool_use", "server_tool_use", "mcp_tool_result"] {
            let content = json!([{ "type": "text", "text": "x" }, { "type": kind }]);
            assert_eq!(at("message.content", content), strange, "{kind}");
        }
        // The report has one place.
        assert_eq!(with_value(1, "usage_report", None), strange);
        assert_eq!(at("message.usage_report", report(limits())), strange);
        for i in [0, 2] {
            let seen = with_value(i, "usage_report", Some(report(limits())));
            assert_eq!(seen, strange, "{i}");
        }
    }

    #[test]
    fn what_the_documentation_adds_does_not_stop_anything() {
        let plugin = json!([{ "plugin": "MARK", "type": "path-not-found", "message": "MARK" }]);
        let edits = json!({ "applied_edits": [{ "type": "clear_tool_uses_20250919" }] });
        for (i, path, value) in [
            (0, "plugin_errors", plugin),
            (0, "tools", json!(["Task", "tool_use"])),
            (1, "context_usage", json!({ "totalTokens": 5 })),
            (1, "message.usage.output_tokens", json!(5)),
            (1, "message.context_management", edits),
            (2, "modelUsage.m.costBasis", json!("list")),
            (2, "modelUsage.m.costBasis", json!("managed")),
            (2, "modelUsage.m.costBasis", json!("unknown")),
            (2, "modelUsage.m.contextWindow", json!(200000)),
            (2, "modelUsage.m.maxOutputTokens", json!(32000)),
            (2, "modelUsage.m.canonicalModel", json!("MARK")),
            (2, "usage.schema_version", json!(2)),
            (2, "usage.request_id", json!("MARK")),
            (2, "usage.service_tier", json!("standard")),
            (2, "usage.iterations", json!([{ "input_tokens": 1 }])),
            (
                2,
                "usage.server_tool_use",
                json!({ "web_search_requests": 1 }),
            ),
            (2, "usage.output_tokens_details", Value::Null),
            (2, "errors", json!([])),
            (2, "queued_turn_count", json!(1)),
            (2, "result_index", json!(3)),
            (2, "local_command", json!("usage")),
            (2, "terminal_reason", json!("completed")),
        ] {
            let seen = with_value(i, path, Some(value.clone()));
            assert_eq!(seen, told(limits()), "{i} {path} {value}");
        }
        // And whatever may come later, in every object of the three.
        for (i, place) in [
            (0, ""),
            (1, ""),
            (1, "message."),
            (1, "message.usage."),
            (1, "usage_report."),
            (1, "usage_report.session."),
            (1, "usage_report.session.model_usage.m."),
            (1, "usage_report.rate_limits."),
            (2, ""),
            (2, "usage."),
            (2, "modelUsage.m."),
        ] {
            for name in [
                "not_known_yet",
                "new_error",
                "new_tokens",
                "newTurnCost",
                "x_requests",
            ] {
                for value in [
                    json!(1),
                    json!("1"),
                    json!(true),
                    Value::Null,
                    json!([1, "x"]),
                    json!({ "type": "error", "is_error": true, "error": "x", "num_turns": 1 }),
                    json!([{ "type": "tool_use", "usage": { "input_tokens": 9 } }]),
                ] {
                    let path = format!("{place}{name}");
                    let seen = with_value(i, &path, Some(value.clone()));
                    assert_eq!(seen, told(limits()), "{i} {path} {value}");
                }
            }
        }
    }

    #[test]
    fn a_name_that_comes_twice_decides_nothing() {
        let good: Vec<_> = events(limits()).iter().map(Value::to_string).collect();
        let read = |lines: &[String]| {
            let mut stream = Stream::default();
            for line in lines {
                stream.push_line(line.as_bytes())?;
            }
            stream.finish(NOW)
        };
        assert_eq!(read(&good), told(limits()));
        let strange = Err(FetchError::UnsupportedResponse);
        // Every field of the three events, with something else before or after it.
        let mut seen = 0;
        for (i, line) in good.iter().enumerate() {
            for (at, _) in line.match_indices(['{', ',']) {
                let rest = &line[at + 1..];
                let Some(end) = rest.strip_prefix('"').and_then(|name| name.find("\":")) else {
                    continue;
                };
                let name = &rest[..end + 2];
                seen += 1;
                for other in ["null", "0", "{}"] {
                    let mut all = good.clone();
                    all[i] = format!("{}{name}:{other},{rest}", &line[..at + 1]);
                    assert_eq!(read(&all), strange, "{name} before, in {i}");
                }
            }
        }
        assert!(seen > 50, "{seen}");
        for (from, to) in [
            (r#""percent":12"#, r#""percent":99,"percent":12"#),
            (r#""percent":12"#, r#""percent":12,"perc\u0065nt":12"#),
            (
                r#""kind":"session""#,
                r#""kind":"weekly_scoped","kind":"session""#,
            ),
            (r#""num_turns":0"#, r#""num_turns":1,"num_turns":0"#),
            (r#""is_error":false"#, r#""is_error":true,"is_error":false"#),
        ] {
            let all: Vec<_> = good.iter().map(|line| line.replace(from, to)).collect();
            assert_ne!(all, good, "{from}");
            assert_eq!(read(&all), strange, "{to}");
        }
        let scope = r#""scope":{"model":{"display_name":"x"}},"scope":null"#;
        let all: Vec<_> = good
            .iter()
            .map(|line| line.replace(r#""scope":null"#, scope))
            .collect();
        assert_eq!(read(&all), strange);
        // Two objects may of course have the same names, and broken text is still that.
        let mut stream = Stream::default();
        let broken = br#"{"type":"x","a":1,"a":2"#;
        assert!(stream
            .push_line(br#"{"type":"x","a":{"b":1},"c":{"b":1}}"#)
            .is_ok());
        assert!(stream.push_line(broken).is_err());
    }

    #[test]
    fn each_event_comes_once_and_in_its_order() {
        let strange = Err(FetchError::UnsupportedResponse);
        let good = events(limits());
        let pick = |order: &[usize]| {
            let events: Vec<_> = order.iter().map(|&i| good[i].clone()).collect();
            receive(&events)
        };
        assert!(pick(&[0, 1, 2]).is_ok());
        for order in [
            &[][..],
            &[0],
            &[0, 1],
            &[0, 2],
            &[1, 2],
            &[1, 0, 2],
            &[0, 2, 1],
            &[2, 0, 1],
            &[0, 0, 1, 2],
            &[0, 1, 1, 2],
            &[0, 1, 2, 2],
            &[0, 1, 2, 1],
            &[0, 1, 2, 0],
        ] {
            assert_eq!(pick(order), strange, "{order:?}");
        }
        let with = |i: usize, key: &str, value: Value| {
            let mut all = good.clone();
            all[i][key] = value;
            receive(&all)
        };
        // A model answered, or a cost was counted.
        for (key, value) in [
            ("num_turns", json!(1)),
            ("total_cost_usd", json!(0.01)),
            ("usage", json!({ "cache_read_input_tokens": 3 })),
            ("modelUsage", json!({ "m": { "inputTokens": 3 } })),
        ] {
            assert_eq!(with(2, key, value), strange, "{key}");
        }
        let idle =
            json!({ "m": { "inputTokens": 0, "contextWindow": 200000, "maxOutputTokens": 9 } });
        assert!(with(2, "modelUsage", idle).is_ok(), "nothing was used");
        let mut spent = report(limits());
        spent["session"]["total_cost_usd"] = json!(0.2);
        assert_eq!(with(1, "usage_report", spent), strange);
        assert_eq!(
            with(1, "error", json!("rate_limit")),
            Err(FetchError::Unavailable)
        );
        let login = with(1, "error", json!("authentication_failed"));
        assert_eq!(login, Err(FetchError::AuthRequired));

        let failed = Err(FetchError::Unavailable);
        assert_eq!(with(2, "is_error", json!(true)), failed);
        assert_eq!(with(2, "subtype", json!("error_during_execution")), failed);
        assert_eq!(with(2, "is_error", Value::Null), strange);
        assert_eq!(with(2, "subtype", Value::Null), strange);
        let mut early = good[2].clone();
        early["is_error"] = json!(true);
        assert_eq!(receive(&[good[0].clone(), early]), failed);
    }

    #[test]
    fn broken_lines_are_invalid() {
        for line in [
            &b"{"[..],
            b"{\"type\":\"system\"",
            b"\xff",
            b"{\"type\":\"\xc3\"}",
            b"text",
        ] {
            let mut stream = Stream::default();
            assert_eq!(stream.push_line(line), Err(FetchError::InvalidData));
        }
        let mut stream = Stream::default();
        let line = events(limits())[0].to_string() + "\r\n";
        assert_eq!(stream.push_line(line.as_bytes()), Ok(()));
    }
}
