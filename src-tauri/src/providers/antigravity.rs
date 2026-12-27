//! Reads the answer of `agy usage --json`. One successful answer of one version has been measured:
//! `status` and `command.data.groups`, whole numbers among the fractions, and buckets without a
//! `reset_time`. What a failure looks like is not known, so it is never taken for a missing login.
//! The other two places of the groups come from the app this one is based on.

use chrono::DateTime;
use serde::Deserialize;
use serde_json::Value;

use crate::models::{
    FetchError, Observation, Presence, UsageGroup, UsageWindow, WindowAvailability, WindowKind,
};

pub const ARGS: &str = "usage --json";

#[derive(Deserialize)]
struct Group {
    #[serde(default)]
    name: Value,
    #[serde(default)]
    buckets: Vec<Value>,
}

/// `bytes` is everything the program wrote before it ended successfully.
pub fn parse_usage(bytes: &[u8], now_ms: i64) -> Result<Observation, FetchError> {
    // Anything in front of or after the one document is an error.
    let text = std::str::from_utf8(bytes).map_err(|_| FetchError::InvalidData)?;
    let answer: Value = serde_json::from_str(text).map_err(|_| FetchError::InvalidData)?;
    if answer.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        return Err(FetchError::Unavailable);
    }
    let data = answer
        .pointer("/command/data")
        .or_else(|| answer.get("data"))
        .unwrap_or(&answer);
    let groups = data.get("groups").ok_or(FetchError::InvalidData)?;
    let groups = Vec::<Group>::deserialize(groups).map_err(|_| FetchError::InvalidData)?;

    let mut wrong = false;
    // Whether any group has a limit of this length, usable or not.
    let mut named = [false; 2];
    let mut highest: [Option<UsageWindow>; 2] = [None; 2];
    for group in &groups {
        let name = group_of(group.name.as_str().unwrap_or_default());
        for bucket in &group.buckets {
            let (i, kind) = match bucket.get("window").and_then(Value::as_str) {
                Some("5h") => (0, WindowKind::FiveHour),
                Some("weekly") => (1, WindowKind::Weekly),
                _ => continue,
            };
            named[i] = true;
            // An amount without a share cannot be shown as a percentage.
            let Some(remaining) = bucket.get("remaining_fraction") else {
                continue;
            };
            let window = window(remaining, bucket.get("reset_time"), name)
                .and_then(|window| window.checked(kind, now_ms));
            let Some(window) = window else {
                wrong = true;
                continue;
            };
            let gemini = Some(UsageGroup::Gemini);
            let higher = highest[i].is_none_or(|best| {
                let (used, most) = (window.used_percent, best.used_percent);
                used > most || (used == most && window.group == gemini && best.group != gemini)
            });
            if higher {
                highest[i] = Some(window);
            }
        }
    }
    let [five_hour, weekly] = highest;
    match (five_hour.or(weekly), wrong) {
        (Some(_), _) => Ok(Observation {
            observed_at_ms: Some(now_ms),
            five_hour,
            weekly,
            availability: WindowAvailability {
                five_hour: presence(five_hour, named[0]),
                weekly: presence(weekly, named[1]),
            },
        }),
        (None, true) => Err(FetchError::InvalidData),
        (None, false) => Err(FetchError::NoData),
    }
}

fn presence(window: Option<UsageWindow>, named: bool) -> Presence {
    match (window, named) {
        (Some(_), _) => Presence::Present,
        (None, true) => Presence::Unknown,
        (None, false) => Presence::Absent,
    }
}

fn window(remaining: &Value, reset: Option<&Value>, group: UsageGroup) -> Option<UsageWindow> {
    let remaining = remaining.as_f64().filter(|r| (0.0..=1.0).contains(r))?;
    let reset_at_ms = match reset {
        None => None,
        Some(time) => Some(
            DateTime::parse_from_rfc3339(time.as_str()?)
                .ok()?
                .timestamp_millis(),
        ),
    };
    Some(UsageWindow {
        // In this order 0.8 is 20, and not a little less.
        used_percent: 100.0 - remaining * 100.0,
        reset_at_ms,
        group: Some(group),
    })
}

/// The name itself goes no further.
fn group_of(name: &str) -> UsageGroup {
    let name = name.to_lowercase();
    if name.contains("gemini") {
        UsageGroup::Gemini
    } else if name.contains("claude") || name.contains("gpt") {
        UsageGroup::ThirdParty
    } else {
        UsageGroup::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_893_456_000_000; // 2030-01-01T00:00:00Z

    fn bucket(window: &str, remaining: Value) -> Value {
        json!({ "id": "MARK", "window": window, "remaining_fraction": remaining, "reset_time": "2030-01-01T04:00:00Z" })
    }
    fn answer(groups: Value) -> Value {
        json!({ "status": "SUCCESS", "command": { "name": "usage", "data": { "groups": groups } } })
    }
    fn parse(answer: &Value) -> Result<Observation, FetchError> {
        parse_usage(answer.to_string().as_bytes(), NOW)
    }
    fn five_hour(groups: Value) -> Option<(f64, UsageGroup)> {
        let window = parse(&answer(groups)).ok()?.five_hour?;
        Some((window.used_percent, window.group?))
    }

    #[test]
    fn the_most_used_group_counts_for_each_window() {
        let groups = json!([
            { "name": "Gemini Models", "buckets": [bucket("5h", json!(0.977)), bucket("weekly", json!(0.4))] },
            { "name": "Claude and GPT models", "buckets": [bucket("5h", json!(0.25)), bucket("weekly", json!(0.895))] }
        ]);
        let data = json!({ "groups": groups });
        // The three places in which the groups may be.
        for answer in [
            answer(groups),
            json!({ "status": "SUCCESS", "data": data }),
            json!({ "status": "SUCCESS", "groups": data["groups"] }),
        ] {
            let seen = parse(&answer).unwrap();
            let (short, long) = (seen.five_hour.unwrap(), seen.weekly.unwrap());
            assert_eq!(short.used_percent, 75.0);
            assert_eq!(short.group, Some(UsageGroup::ThirdParty));
            assert_eq!(short.reset_at_ms, Some(NOW + 4 * 3_600_000));
            assert_eq!(long.used_percent, 60.0);
            assert_eq!(long.group, Some(UsageGroup::Gemini));
            assert_eq!(seen.observed_at_ms, Some(NOW));
        }
        // The same share: Gemini first, wherever it stands. Otherwise the first one.
        let group = |name: &str| json!({ "name": name, "buckets": [bucket("5h", json!(0.5))] });
        let (gemini, gpt, other) = (group("gemini"), group("GPT"), group("MARK"));
        for (groups, expected) in [
            (json!([gpt, gemini, other]), UsageGroup::Gemini),
            (json!([gemini, gpt]), UsageGroup::Gemini),
            (json!([other, gpt]), UsageGroup::Other),
            (json!([gpt, other]), UsageGroup::ThirdParty),
        ] {
            assert_eq!(five_hour(groups), Some((50.0, expected)));
        }
    }

    #[test]
    fn shares_are_checked_and_amounts_are_not_guessed() {
        let one =
            |bucket: Value| parse(&answer(json!([{ "name": "Gemini", "buckets": [bucket] }])));
        for (remaining, used) in [(json!(0), 100.0), (json!(1), 0.0), (json!(1.0), 0.0)] {
            let seen = one(bucket("5h", remaining)).unwrap();
            assert_eq!(seen.five_hour.unwrap().used_percent, used);
            assert!(seen.weekly.is_none());
        }
        for remaining in [json!(-0.01), json!(1.01), json!("0.5"), json!(null)] {
            let result = one(bucket("5h", remaining));
            assert_eq!(result, Err(FetchError::InvalidData));
        }
        for window in ["5H", "five_hour", "week", "daily", "MARK", ""] {
            assert_eq!(one(bucket(window, json!(0.5))), Err(FetchError::NoData));
        }
        let amount = json!({ "window": "5h", "remaining": 5, "limit": 10 });
        assert_eq!(one(amount), Err(FetchError::NoData));
        // Without a reset time the share still counts. With one that cannot be right it does not.
        let with_reset = |time: Value| {
            let mut bucket = bucket("5h", json!(0.5));
            bucket["reset_time"] = time;
            one(bucket)
        };
        let mut open = bucket("5h", json!(0.5));
        open.as_object_mut().unwrap().remove("reset_time");
        let open = one(open).unwrap().five_hour.unwrap();
        assert_eq!((open.used_percent, open.reset_at_ms), (50.0, None));
        for time in [
            json!("2029-12-31T23:59:59Z"),
            json!("2031-01-01T00:00:00Z"),
            json!("tomorrow"),
            json!(null),
            json!(1_893_470_400),
        ] {
            assert_eq!(with_reset(time), Err(FetchError::InvalidData));
        }
        // A wrong entry with the highest use does not hide a right one.
        let mut over = bucket("5h", json!(0.0));
        over["reset_time"] = json!("2029-01-01T00:00:00Z");
        let groups = json!([{ "name": "Gemini", "buckets": [over, bucket("5h", json!(0.9))] }]);
        assert_eq!(five_hour(groups), Some((10.0, UsageGroup::Gemini)));
    }

    #[test]
    fn a_limit_is_missing_only_if_no_group_has_it() {
        let seen = |buckets: Value| {
            let groups = json!([
                { "name": "Gemini", "buckets": [bucket("weekly", json!(0.5))] },
                { "name": "GPT", "buckets": buckets }
            ]);
            parse(&answer(groups)).unwrap().availability
        };
        let of = |five_hour| WindowAvailability {
            five_hour,
            weekly: Presence::Present,
        };
        assert_eq!(seen(json!([])), of(Presence::Absent));
        assert_eq!(
            seen(json!([bucket("daily", json!(0.1))])),
            of(Presence::Absent)
        );
        assert_eq!(
            seen(json!([bucket("5h", json!(0.1))])),
            of(Presence::Present)
        );
        // There, but of no use: wrong, over, or only an amount.
        for bucket in [
            bucket("5h", json!(1.5)),
            json!({ "window": "5h", "remaining_fraction": 0.5, "reset_time": "2029-12-31T00:00:00Z" }),
            json!({ "window": "5h", "remaining": 5, "limit": 10 }),
        ] {
            assert_eq!(seen(json!([bucket])), of(Presence::Unknown));
        }
    }

    #[test]
    fn everything_else_is_not_a_success() {
        let good = answer(json!([{ "name": "Gemini", "buckets": [bucket("5h", json!(0.5))] }]));
        for status in [
            json!("ERROR"),
            json!("success"),
            json!("MARK"),
            json!(null),
            json!(true),
        ] {
            let mut answer = good.clone();
            answer["status"] = status;
            assert_eq!(parse(&answer), Err(FetchError::Unavailable));
        }
        for path in ["/command", "/command/data"] {
            let mut data = good.pointer(path).unwrap().clone();
            assert_eq!(parse(&data), Err(FetchError::Unavailable), "no status");
            data["status"] = json!("ERROR");
            assert_eq!(parse(&data), Err(FetchError::Unavailable));
        }
        assert_eq!(parse(&answer(json!([]))), Err(FetchError::NoData));
        assert_eq!(
            parse(&answer(json!([{ "name": "Gemini" }]))),
            Err(FetchError::NoData)
        );
        for answer in [
            answer(json!({})),
            answer(json!(["MARK"])),
            json!({ "status": "SUCCESS" }),
        ] {
            assert_eq!(parse(&answer), Err(FetchError::InvalidData), "{answer}");
        }
        let text = good.to_string();
        for bytes in [
            String::new(),
            format!("Update available\n{text}"),
            format!("{text}\nbye"),
            format!("{text}{text}"),
            text[..text.len() - 1].to_string(),
        ] {
            let result = parse_usage(bytes.as_bytes(), NOW);
            assert_eq!(result, Err(FetchError::InvalidData), "{bytes}");
        }
    }

    /// The measured form with made-up numbers and texts.
    fn measured() -> Value {
        json!({
            "status": "SUCCESS",
            "command": { "name": "usage", "data": {
                "description": "MARK1",
                "groups": [
                    { "name": "Gemini Models", "description": "MARK2", "buckets": [
                        { "id": "MARK3", "name": "MARK4", "description": "MARK5", "window": "weekly",
                          "remaining_fraction": 0.75, "reset_time": "2030-01-05T00:00:00Z" },
                        { "id": "MARK6", "name": "MARK7", "window": "5h", "remaining_fraction": 1 }
                    ] },
                    { "name": "MARK8", "description": "MARK9", "buckets": [
                        { "id": "MARK10", "name": "MARK11", "description": "MARK12", "window": "weekly",
                          "remaining_fraction": 1, "reset_time": "2030-01-07T00:00:00+09:00" },
                        { "id": "MARK13", "name": "MARK14", "window": "5h", "remaining_fraction": 0.96875 }
                    ] }
                ]
            } },
            "duration_seconds": 0,
            "response": "MARK15",
            "usage": { "MARK16": 0, "MARK17": 12 },
            "MARK18": 1,
            "MARK19": "MARK20"
        })
    }

    #[test]
    fn the_measured_form_is_read_without_its_texts() {
        let seen = parse(&measured()).unwrap();
        let (short, long) = (seen.five_hour.unwrap(), seen.weekly.unwrap());
        assert_eq!((short.used_percent, short.reset_at_ms), (3.125, None));
        assert_eq!(short.group, Some(UsageGroup::Other));
        assert_eq!(
            (long.used_percent, long.group),
            (25.0, Some(UsageGroup::Gemini))
        );
        assert_eq!(long.reset_at_ms, Some(NOW + 4 * 86_400_000));
        assert!(!format!("{seen:?}").contains("MARK"));
    }

    #[test]
    fn a_missing_reset_time_is_not_borrowed() {
        let mut most = bucket("5h", json!(0.2));
        most.as_object_mut().unwrap().remove("reset_time");
        let other = json!({ "name": "GPT", "buckets": [bucket("5h", json!(0.6)), bucket("weekly", json!(0.9))] });
        for groups in [
            json!([{ "name": "Gemini", "buckets": [most] }, other]),
            json!([other, { "name": "Gemini", "buckets": [most] }]),
        ] {
            let seen = parse(&answer(groups)).unwrap();
            let window = seen.five_hour.unwrap();
            assert_eq!((window.used_percent, window.reset_at_ms), (80.0, None));
            assert_eq!(window.group, Some(UsageGroup::Gemini));
            assert!(seen.weekly.unwrap().reset_at_ms.is_some());
        }
    }

    #[test]
    fn the_limit_of_the_warning_is_met_exactly() {
        for (remaining, red) in [(0.1001, false), (0.1, true), (0.0, true), (0.8, false)] {
            let groups = json!([{ "name": "Gemini", "buckets": [bucket("5h", json!(remaining))] }]);
            let (used, _) = five_hour(groups).unwrap();
            assert_eq!(used >= 90.0, red, "{remaining}");
        }
    }

    #[test]
    fn shares_are_compared_before_they_are_rounded() {
        let group = |name: &str, remaining: f64| json!({ "name": name, "buckets": [bucket("5h", json!(remaining))] });
        for groups in [
            json!([group("Gemini", 0.2002), group("GPT", 0.2001)]),
            json!([group("GPT", 0.2001), group("Gemini", 0.2002)]),
        ] {
            let (used, group) = five_hour(groups).unwrap();
            assert!((used - 79.99).abs() < 1e-9);
            assert_eq!(group, UsageGroup::ThirdParty);
        }
    }

    #[test]
    fn names_go_no_further() {
        let groups = json!([
            { "name": "MARK@example.com", "MARK": "MARK", "buckets": [bucket("5h", json!(0.1))] },
            { "name": 7, "buckets": [bucket("weekly", json!(0.2))] }
        ]);
        let seen = parse(&answer(groups)).unwrap();
        let sent = serde_json::to_value([seen.five_hour, seen.weekly]).unwrap();
        assert_eq!(sent[0]["group"], json!("other"));
        assert_eq!(sent[0].as_object().unwrap().len(), 3);
        assert!(!format!("{sent} {seen:?}").contains("MARK"));
    }
}
