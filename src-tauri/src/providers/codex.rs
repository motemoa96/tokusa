//! The conversation with `codex app-server`: one initialization, one read of the usage limits.
//! Only the fields named here are read. Everything else in an answer is skipped while parsing.

use std::collections::BTreeMap;

use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::models::{FetchError, Observation, UsageWindow, WindowKind};

pub const ARGS: &str = "app-server";

pub const INITIALIZE: &str = concat!(
    r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"tokusa","title":"tokusa","version":""#,
    env!("CARGO_PKG_VERSION"),
    r#""}}}"#,
    "\n"
);
const READ_LIMITS: &str = concat!(
    r#"{"method":"initialized","params":{}}"#,
    "\n",
    r#"{"id":2,"method":"account/rateLimits/read"}"#,
    "\n"
);

const INVALID_REQUEST: i64 = -32600;
/// Codex has no error code of its own for a missing login: a broken configuration and an
/// unsupported provider answer with the same code. Checked against rust-v0.180.0,
/// `get_account_rate_limits_response` in app-server/src/request_processors/account_processor.rs.
const LOGIN_NEEDED: [&str; 2] = [
    "codex account authentication required to read rate limits",
    "chatgpt authentication required to read rate limits",
];

#[derive(Debug, PartialEq)]
pub enum Step<T = Observation> {
    Wait,
    Send(&'static str),
    /// The answer, or why there is none. What comes after it can still spoil it.
    Done(Result<T, FetchError>),
}

/// How many of the two requests have been answered.
#[derive(Default)]
pub struct Session {
    answered: i64,
}

/// Each field is None only if it is missing. One of the wrong type, `null` included, makes the
/// whole line invalid.
#[derive(Deserialize)]
struct Envelope {
    #[serde(default, deserialize_with = "present")]
    id: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    method: Option<String>,
    #[serde(default, deserialize_with = "present")]
    result: Option<BTreeMap<String, IgnoredAny>>,
    #[serde(default, deserialize_with = "present")]
    error: Option<RpcError>,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    field: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(field).map(Some)
}

#[derive(Deserialize)]
struct RpcError {
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct LimitsAnswer {
    result: RateLimitsResult,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RateLimitsResult {
    /// Judged only if it is used.
    rate_limits: Option<Value>,
    rate_limits_by_limit_id: Option<Buckets>,
}

#[derive(Deserialize)]
struct Buckets {
    codex: Option<Bucket>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bucket {
    limit_id: Option<String>,
    primary: Option<Window>,
    secondary: Option<Window>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Window {
    used_percent: f64,
    window_duration_mins: Option<i64>,
    resets_at: Option<i64>,
}

impl Session {
    /// Takes one line of output. An error ends the conversation.
    pub fn receive(&mut self, line: &[u8], now_ms: i64) -> Result<Step, FetchError> {
        // The parser skips over text nobody asked for without looking at it.
        let line = std::str::from_utf8(line).map_err(|_| FetchError::InvalidData)?;
        let message: Envelope = serde_json::from_str(line).map_err(|_| FetchError::InvalidData)?;
        if message.method.is_some() {
            // Without an id it is a notification. With one, the server wants something from us.
            let answers = message.result.is_some() || message.error.is_some();
            return if message.id.is_none() && !answers {
                Ok(Step::Wait)
            } else {
                Err(FetchError::InvalidData)
            };
        }
        // An error of the first request is the last thing to expect as well.
        let expected = self.answered + 1;
        if expected > 2 || message.id != Some(Value::from(expected)) {
            return Err(FetchError::InvalidData);
        }
        match (message.result, message.error) {
            (None, Some(error)) => {
                self.answered = 2;
                let error = classify_codex_error(expected, error.code, &error.message);
                Ok(Step::Done(Err(error)))
            }
            (Some(_), None) if expected == 1 => {
                self.answered = 1;
                Ok(Step::Send(READ_LIMITS))
            }
            (Some(_), None) => {
                self.answered = 2;
                let answer: LimitsAnswer =
                    serde_json::from_str(line).map_err(|_| FetchError::InvalidData)?;
                Ok(Step::Done(parse_limits(&answer.result, now_ms)))
            }
            _ => Err(FetchError::InvalidData),
        }
    }
}

/// The text is only compared. It never leaves this function.
fn classify_codex_error(id: i64, code: i64, message: &str) -> FetchError {
    if id == 2 && code == INVALID_REQUEST && LOGIN_NEEDED.contains(&message) {
        FetchError::AuthRequired
    } else {
        FetchError::Unavailable
    }
}

/// Windows are told apart by their length, never by being first or second.
pub fn parse_limits(result: &RateLimitsResult, now_ms: i64) -> Result<Observation, FetchError> {
    let is_codex = |b: &Bucket| b.limit_id.as_deref().is_none_or(|id| id == "codex");
    let single;
    let bucket = match (&result.rate_limits_by_limit_id, &result.rate_limits) {
        // Under this name, the limits of something else are a contradiction.
        (Some(Buckets { codex: Some(b) }), _) if !is_codex(b) => {
            return Err(FetchError::InvalidData);
        }
        (Some(buckets), _) => buckets.codex.as_ref(),
        (None, Some(value)) => {
            single = Bucket::deserialize(value).map_err(|_| FetchError::InvalidData)?;
            Some(&single).filter(|b| is_codex(b))
        }
        (None, None) => None,
    }
    .ok_or(FetchError::NoData)?;
    let windows: Vec<_> = [&bucket.primary, &bucket.secondary]
        .into_iter()
        .flatten()
        .filter_map(|window| {
            let kind = match window.window_duration_mins? {
                300 => WindowKind::FiveHour,
                10080 => WindowKind::Weekly,
                _ => return None,
            };
            let reset_at_ms = window.resets_at.map(|seconds| seconds.saturating_mul(1000));
            Some((
                kind,
                UsageWindow {
                    used_percent: window.used_percent,
                    reset_at_ms,
                    group: None,
                },
            ))
        })
        .collect();
    let seen = Observation::new(&windows, Some(now_ms), now_ms)?;
    // One slot is used, the other is empty: there is no other limit. One of an unknown length,
    // on the other hand, tells nothing.
    let alone = bucket.primary.is_none() || bucket.secondary.is_none();
    Ok(if alone { seen.complete() } else { seen })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Presence, WindowAvailability};
    use serde_json::json;

    const NOW: i64 = 1_893_456_000_000;
    const DAY: i64 = 24 * 60 * 60;

    fn after(seconds: i64) -> i64 {
        NOW / 1000 + seconds
    }

    fn window(used: i64, minutes: i64, seconds: i64) -> Value {
        json!({ "usedPercent": used, "windowDurationMins": minutes, "resetsAt": after(seconds) })
    }

    fn parse(result: Value) -> Result<Observation, FetchError> {
        let result = serde_json::from_value(result).map_err(|_| FetchError::InvalidData)?;
        parse_limits(&result, NOW)
    }

    fn codex(primary: Value, secondary: Value) -> Value {
        json!({ "rateLimitsByLimitId": { "codex": { "primary": primary, "secondary": secondary } } })
    }

    fn ready() -> Session {
        Session { answered: 1 }
    }

    fn receive(session: &mut Session, message: Value) -> Result<Step, FetchError> {
        session.receive(message.to_string().as_bytes(), NOW)
    }

    #[test]
    fn sends_exactly_the_three_specified_lines() {
        assert_eq!(
            format!("{INITIALIZE}{READ_LIMITS}"),
            concat!(
                r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"tokusa","title":"tokusa","version":"0.1.0"}}}"#,
                "\n",
                r#"{"method":"initialized","params":{}}"#,
                "\n",
                r#"{"id":2,"method":"account/rateLimits/read"}"#,
                "\n",
            )
        );
        let mut session = Session::default();
        assert_eq!(
            receive(&mut session, json!({"id":1,"result":{}})),
            Ok(Step::Send(READ_LIMITS))
        );
    }

    /// The shape measured with Codex 0.180.0, with made-up numbers.
    #[test]
    fn weekly_window_alone_is_a_normal_answer() {
        let seen = parse(codex(window(25, 10080, DAY), Value::Null)).unwrap();
        assert_eq!(seen.five_hour, None);
        let there = WindowAvailability {
            five_hour: Presence::Absent,
            weekly: Presence::Present,
        };
        assert_eq!(seen.availability, there);
        let weekly = UsageWindow {
            used_percent: 25.0,
            reset_at_ms: Some(after(DAY) * 1000),
            group: None,
        };
        assert_eq!(
            (seen.weekly, seen.observed_at_ms),
            (Some(weekly), Some(NOW))
        );
    }

    #[test]
    fn windows_are_told_apart_by_length() {
        let (five, week) = (window(10, 300, 3600), window(20, 10080, DAY));
        let seen = parse(codex(five.clone(), week.clone())).unwrap();
        assert_eq!(seen.five_hour.unwrap().used_percent, 10.0);
        assert_eq!(seen.weekly.unwrap().used_percent, 20.0);
        assert_eq!(parse(codex(week.clone(), five.clone())), Ok(seen));

        // Another length is not one of the two, however close.
        for minutes in [15, 299, 301, 10079, 0, -300] {
            assert_eq!(
                parse(codex(window(10, minutes, 600), Value::Null)),
                Err(FetchError::NoData)
            );
            let seen = parse(codex(window(10, minutes, 600), week.clone())).unwrap();
            assert_eq!(seen.five_hour, None);
            assert_eq!(seen.availability.five_hour, Presence::Unknown);
        }
        // Two windows of one length contradict each other.
        assert_eq!(
            parse(codex(week.clone(), window(30, 10080, DAY))),
            Err(FetchError::InvalidData)
        );
        assert_eq!(
            parse(codex(Value::Null, Value::Null)),
            Err(FetchError::NoData)
        );
    }

    #[test]
    fn only_the_codex_bucket_counts() {
        let (mine, other) = (window(10, 10080, DAY), window(99, 10080, DAY));
        let bucket =
            |id: Value, w: &Value| json!({ "limitId": id, "primary": w, "secondary": null });
        let used = |result: Value| parse(result).map(|seen| seen.weekly.unwrap().used_percent);

        let both = json!({
            "rateLimits": bucket(json!("codex"), &other),
            "rateLimitsByLimitId": { "other": bucket(json!("other"), &other), "codex": bucket(json!("codex"), &mine) }
        });
        assert_eq!(used(both), Ok(10.0));
        // A map without Codex is an answer: the single view must not replace it.
        for map in [
            json!({}),
            json!({ "other": bucket(json!("other"), &other) }),
            json!({ "codex": null }),
        ] {
            let result =
                json!({ "rateLimits": bucket(json!("codex"), &mine), "rateLimitsByLimitId": map });
            assert_eq!(used(result), Err(FetchError::NoData));
        }
        // Without a map the single view is used, unless it says that it is something else.
        for id in [json!("codex"), Value::Null] {
            assert_eq!(
                used(json!({ "rateLimits": bucket(id.clone(), &mine) })),
                Ok(10.0)
            );
            let result = json!({ "rateLimits": bucket(id, &mine), "rateLimitsByLimitId": null });
            assert_eq!(used(result), Ok(10.0));
        }
        assert_eq!(
            used(json!({ "rateLimits": bucket(json!("other"), &mine) })),
            Err(FetchError::NoData)
        );
        assert_eq!(used(json!({})), Err(FetchError::NoData));
    }

    #[test]
    fn numbers_out_of_range_are_not_shown() {
        let none = Err(FetchError::InvalidData);
        for used in [-1, 101, i64::MAX] {
            assert_eq!(parse(codex(window(used, 10080, DAY), Value::Null)), none);
        }
        // Past, too far away, milliseconds instead of seconds, overflow.
        for resets_at in [0, after(-1), after(9 * DAY), NOW, i64::MAX, i64::MIN] {
            let window =
                json!({ "usedPercent": 1, "windowDurationMins": 10080, "resetsAt": resets_at });
            assert_eq!(parse(codex(window, Value::Null)), none, "{resets_at}");
        }
        for window in [
            json!({ "usedPercent": "1" }),
            json!({ "usedPercent": null }),
            json!([]),
            json!(7),
        ] {
            assert_eq!(parse(codex(window, Value::Null)), none);
        }
        let zero = parse(codex(window(0, 300, 60), window(100, 10080, 60))).unwrap();
        assert_eq!(
            (
                zero.five_hour.unwrap().used_percent,
                zero.weekly.unwrap().used_percent
            ),
            (0.0, 100.0)
        );
    }

    #[test]
    fn only_the_two_known_sentences_mean_a_missing_login() {
        let ended = |error| Ok(Step::Done(Err(error)));
        let refuse = |session: &mut Session, id: i64, code: i64, message: &str| {
            receive(
                session,
                json!({ "id": id, "error": { "code": code, "message": message } }),
            )
        };
        for text in LOGIN_NEEDED {
            assert_eq!(
                refuse(&mut ready(), 2, -32600, text),
                ended(FetchError::AuthRequired)
            );
            for other in [
                format!("{text}."),
                format!(" {text}"),
                format!("error: {text}"),
                text.to_uppercase(),
                format!("{text} "),
                format!("{text}\n"),
                text[..text.len() - 1].to_string(),
                text.replacen('a', "\u{430}", 1), // looks the same
            ] {
                assert_eq!(
                    refuse(&mut ready(), 2, -32600, &other),
                    ended(FetchError::Unavailable),
                    "{other}"
                );
            }
            assert_eq!(
                refuse(&mut ready(), 2, -32603, text),
                ended(FetchError::Unavailable)
            );
            assert_eq!(
                refuse(&mut Session::default(), 1, -32600, text),
                ended(FetchError::Unavailable)
            );
        }
        for (code, text) in [
            (-32600, "failed to load configuration: x"),
            (-32600, ""),
            (-32601, "method not found"),
            (
                -32603,
                "failed to fetch codex rate limits: 401 Unauthorized",
            ),
            (
                -32603,
                "failed to fetch codex rate limits: 429 Too Many Requests",
            ),
        ] {
            assert_eq!(
                refuse(&mut ready(), 2, code, text),
                ended(FetchError::Unavailable)
            );
        }
        let bare = receive(
            &mut ready(),
            json!({ "id": 2, "error": { "code": -32600 } }),
        );
        assert_eq!(bare, ended(FetchError::Unavailable));
    }

    #[test]
    fn a_message_has_text_as_method_and_either_a_result_or_an_error() {
        let wrong = Err(FetchError::InvalidData);
        let good = json!({ "id": 2, "result": codex(window(25, 10080, DAY), Value::Null) });
        assert!(matches!(
            receive(&mut ready(), good.clone()),
            Ok(Step::Done(Ok(_)))
        ));
        for method in [Value::Null, json!(7), json!({}), json!(["x"]), json!(true)] {
            // As a notification of its own, and next to an answer that would be fine.
            assert_eq!(
                receive(&mut ready(), json!({ "method": method })),
                wrong,
                "{method}"
            );
            let mut both = good.clone();
            both["method"] = method;
            assert_eq!(receive(&mut ready(), both), wrong);
        }
        let refusal = json!({ "code": -32600, "message": LOGIN_NEEDED[0] });
        for (key, value) in [
            ("error", refusal.clone()),
            ("error", Value::Null),
            ("method", json!("account/updated")),
        ] {
            let mut both = good.clone();
            both[key] = value;
            assert_eq!(receive(&mut ready(), both.clone()), wrong, "{both}");
        }
        let mixed = json!({ "method": "x", "result": {} });
        assert_eq!(receive(&mut ready(), mixed), wrong);
        let both = json!({ "id": 1, "result": {}, "error": refusal });
        assert_eq!(receive(&mut Session::default(), both), wrong);
        let empty = json!({ "id": 2, "result": null, "error": refusal });
        assert_eq!(receive(&mut ready(), empty), wrong);
    }

    #[test]
    fn after_the_last_answer_only_notifications_may_come() {
        let good = json!({ "id": 2, "result": codex(window(25, 10080, DAY), Value::Null) });
        let refusal = json!({ "id": 2, "error": { "code": -32600, "message": LOGIN_NEEDED[0] } });
        for last in [good.clone(), refusal] {
            for (next, expected) in [
                (json!({ "method": "x", "params": {} }), Ok(Step::Wait)),
                (
                    json!({ "id": 9, "method": "ask" }),
                    Err(FetchError::InvalidData),
                ),
                (good.clone(), Err(FetchError::InvalidData)),
                (
                    json!({ "id": 3, "result": {} }),
                    Err(FetchError::InvalidData),
                ),
                (json!({ "method": 5 }), Err(FetchError::InvalidData)),
            ] {
                let mut session = ready();
                assert!(matches!(
                    receive(&mut session, last.clone()),
                    Ok(Step::Done(_))
                ));
                assert_eq!(receive(&mut session, next.clone()), expected, "{next}");
            }
        }
    }

    #[test]
    fn the_codex_entry_must_be_about_codex() {
        let plain = codex(window(25, 10080, DAY), Value::Null);
        let expected = parse(plain.clone());
        assert!(expected.is_ok());
        let named = |id: Value| {
            let mut answer = plain.clone();
            answer["rateLimitsByLimitId"]["codex"]["limitId"] = id;
            parse(answer)
        };
        assert_eq!(named(json!("codex")), expected);
        assert_eq!(named(Value::Null), expected);
        for id in ["codex_other", "Codex", ""] {
            assert_eq!(named(json!(id)), Err(FetchError::InvalidData), "{id}");
        }
        // The single entry is not used then, so its form does not matter.
        for unused in [json!(7), json!([1]), json!({ "primary": "x" }), Value::Null] {
            let mut answer = plain.clone();
            answer["rateLimits"] = unused.clone();
            assert_eq!(parse(answer), expected, "{unused}");
        }
        for used in [json!(7), json!({ "primary": "x" })] {
            assert_eq!(
                parse(json!({ "rateLimits": used })),
                Err(FetchError::InvalidData)
            );
        }
        let line = r#"{"id":2,"result":{"rateLimitsByLimitId":{"codex":{}},"rateLimits":{]}}"#;
        assert_eq!(
            ready().receive(line.as_bytes(), NOW),
            Err(FetchError::InvalidData)
        );
    }

    #[test]
    fn anything_out_of_order_ends_the_conversation() {
        let wrong = Err(FetchError::InvalidData);
        for message in [
            json!({ "id": 2, "result": {} }),
            json!({ "id": "1", "result": {} }),
            json!({ "id": null, "result": {} }),
            json!({ "result": {} }),
            json!({ "id": 1 }),
            json!({ "id": 1, "result": null }),
            json!({ "id": 1, "error": "text" }),
            json!({ "id": 1, "error": { "code": "-32600", "message": LOGIN_NEEDED[0] } }),
            json!({ "id": 7, "method": "item/commandExecution/requestApproval", "params": {} }),
            json!([]),
            json!("text"),
        ] {
            assert_eq!(
                receive(&mut Session::default(), message.clone()),
                wrong,
                "{message}"
            );
        }
        for message in [
            json!({ "id": 1, "result": {} }),
            json!({ "id": 2, "result": [1] }),
            json!({ "id": 2, "error": { "code": "-32600", "message": LOGIN_NEEDED[0] } }),
        ] {
            assert_eq!(receive(&mut ready(), message.clone()), wrong, "{message}");
        }
        for line in [
            "{",
            "",
            "welcome",
            r#"{"id":2,"id":2,"result":{}}"#,
            "{\"id\":2}\u{0}",
        ] {
            assert_eq!(ready().receive(line.as_bytes(), NOW), wrong, "{line}");
        }
        assert_eq!(ready().receive(b"\xff\xfe", NOW), wrong);
        let notification = json!({ "method": "account/updated", "params": { "planType": "x" } });
        assert_eq!(receive(&mut ready(), notification.clone()), Ok(Step::Wait));
        assert_eq!(
            receive(&mut Session::default(), notification),
            Ok(Step::Wait)
        );
    }

    #[test]
    fn account_fields_make_no_difference() {
        let plain = codex(window(25, 10080, DAY), Value::Null);
        let expected = parse(plain.clone());
        assert!(expected.is_ok());
        let extras = [
            ("accountId", json!("MARK-account")),
            ("planType", json!("MARK-plan")),
            (
                "credits",
                json!({ "hasCredits": true, "unlimited": false, "balance": "MARK-balance" }),
            ),
            (
                "rateLimitResetCredits",
                json!({ "availableCount": 7919, "credits": [{ "id": "MARK-credit" }] }),
            ),
            ("ordinaryUsageAllowed", json!(true)),
            ("ordinaryUsageAllowed", json!(false)),
            ("limitName", json!("MARK-name")),
        ];
        for (key, value) in &extras {
            let mut outer = plain.clone();
            outer[*key] = value.clone();
            assert_eq!(parse(outer), expected, "{key}");
            let mut inner = plain.clone();
            inner["rateLimitsByLimitId"]["codex"][*key] = value.clone();
            assert_eq!(parse(inner), expected, "{key}");
        }
        let mut all = plain;
        for (key, value) in extras {
            all[key] = value.clone();
            all["rateLimitsByLimitId"]["codex"][key] = value;
        }
        assert_eq!(parse(all.clone()), expected);
        let text = format!("{:?}", parse(all));
        assert!(!text.contains("MARK") && !text.contains("7919"));
    }
}
