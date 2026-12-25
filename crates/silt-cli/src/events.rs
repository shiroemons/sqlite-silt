#![forbid(unsafe_code)]
//! `POST /1/events`: clicks, conversions, and views for the search log.
//!
//! The requests are those of the Insights API of Algolia, so that `InstantSearch` and `search-insights`
//! only need another `host`. `@shiroemons/silt-instantsearch` reads the same events for servers without
//! `silt serve`, and both share the cases in `sdks/testdata/events.json`.

use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::instantsearch::resolve_index_name_and_sort;
use crate::search_log::{RequestLog, valid_user_token};
use crate::serve::{HttpResponse, ServeRegistry, percent_decode_component};
use crate::timestamp::Timestamp;

const MAX_EVENTS: usize = 1_000;
const MAX_NAME_CHARS: usize = 64;
/// Most objects or filters of one event.
const MAX_TEXTS: usize = 20;
const MAX_TEXT_CHARS: usize = 512;
/// Last millisecond that has a year of four digits.
const MAX_TIMESTAMP: u64 = 253_402_300_799_999;

/// What a user did with the hits or filters of a search, for the search log.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct EventRecord {
    event: &'static str,
    event_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    event_subtype: Option<&'static str>,
    pub(crate) index: String,
    /// The first search that led to this event.
    #[serde(skip_serializing_if = "Option::is_none")]
    query_id: Option<String>,
    /// All searches that led to this event, if there are several.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    query_ids: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    object_ids: Vec<String>,
    /// Positions of the objects among all hits, from 1 on.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    positions: Vec<u64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    filters: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    value: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    currency: Option<String>,
    /// When it happened by the clock of the client, which can be wrong.
    #[serde(skip_serializing_if = "Option::is_none")]
    client_time: Option<Timestamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) user_token: Option<String>,
}

/// Handles `POST /1/events`. Like Algolia, it takes either all events of a request or none.
#[must_use]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn handle_events(
    body: &[u8],
    registry: &ServeRegistry,
    log: &RequestLog<'_>,
) -> HttpResponse {
    if !log.is_open() {
        return HttpResponse::error(
            404,
            "Not Found",
            "events are only accepted with --search-log",
        );
    }
    let answer = |status: u16, reason: &'static str, message: &str| {
        // `search-insights` and the API clients of Algolia read `message`.
        HttpResponse::json(
            status,
            reason,
            &json!({ "status": status, "message": message }),
        )
    };
    let body: Value = match serde_json::from_slice(body) {
        Ok(body) => body,
        Err(err) => return answer(400, "Bad Request", &format!("invalid JSON body: {err}")),
    };
    let events = parse_events(&body).and_then(|mut events| {
        for (position, event) in &mut events {
            let (alias, _sort) = resolve_index_name_and_sort(&event.index, registry);
            registry
                .get(&alias)
                .map_err(|message| format!("events[{position}]: {message}"))?;
            event.index = alias;
        }
        Ok(events)
    });
    match events {
        Ok(events) => {
            log.events(events.into_iter().map(|(_, event)| event));
            answer(200, "OK", "OK")
        }
        Err(message) => answer(422, "Unprocessable Content", &message),
    }
}

/// Returns the events in `body` with their positions there.
fn parse_events(body: &Value) -> Result<Vec<(usize, EventRecord)>, String> {
    let events = body
        .get("events")
        .and_then(Value::as_array)
        .filter(|events| (1..=MAX_EVENTS).contains(&events.len()))
        .ok_or_else(|| format!("`events` must be a list of 1 to {MAX_EVENTS} events"))?;
    let empty = Map::new();
    let mut records = Vec::with_capacity(events.len());
    for (position, event) in events.iter().enumerate() {
        let event = event.as_object().unwrap_or(&empty);
        // `InstantSearch` tells Algolia which widgets a page has. That is no event of a user.
        if event.get("eventType").and_then(Value::as_str) == Some("instantsearch") {
            continue;
        }
        let record = parse_event(event).map_err(|err| format!("events[{position}]: {err}"))?;
        records.push((position, record));
    }
    Ok(records)
}

fn parse_event(event: &Map<String, Value>) -> Result<EventRecord, String> {
    let text = |key: &str| event.get(key).and_then(Value::as_str);
    let kind = one_of(text("eventType"), ["click", "conversion", "view"])
        .ok_or("`eventType` must be click, conversion, or view")?;
    let event_subtype = event
        .get("eventSubtype")
        .map(|subtype| {
            one_of(subtype.as_str(), ["addToCart", "purchase"])
                .ok_or("`eventSubtype` must be addToCart or purchase")
        })
        .transpose()?;
    let event_name = text("eventName")
        .filter(|name| (1..=MAX_NAME_CHARS).contains(&name.chars().count()))
        .filter(|name| !name.contains(char::is_control))
        .ok_or_else(|| {
            format!(
                "`eventName` must have 1 to {MAX_NAME_CHARS} characters without control characters"
            )
        })?;
    let index = text("index")
        .filter(|index| !index.is_empty())
        .ok_or("`index` must be the name of an index")?;
    let object_ids = texts(event, "objectIDs")?;
    let filters = texts(event, "filters")?;
    if object_ids.is_empty() == filters.is_empty() {
        return Err("either `objectIDs` or `filters` is needed".to_owned());
    }

    let (query_id, query_ids) = query_ids(event)?;
    Ok(EventRecord {
        event: kind,
        event_name: event_name.to_owned(),
        event_subtype,
        index: index.to_owned(),
        query_id,
        query_ids,
        positions: positions(event, object_ids.len())?,
        object_ids,
        filters: describe_filters(&filters),
        value: event.get("value").map(number).transpose()?,
        currency: event.get("currency").map(currency).transpose()?,
        client_time: event.get("timestamp").map(client_time).transpose()?,
        user_token: event.get("userToken").and_then(user_token),
    })
}

fn one_of<const N: usize>(text: Option<&str>, allowed: [&'static str; N]) -> Option<&'static str> {
    allowed.into_iter().find(|name| Some(*name) == text)
}

/// Returns the list of texts in `key`, which is only empty if there is none.
fn texts(event: &Map<String, Value>, key: &str) -> Result<Vec<String>, String> {
    let Some(value) = event.get(key) else {
        return Ok(Vec::new());
    };
    let is_valid = |text: &&str| (1..=MAX_TEXT_CHARS).contains(&text.chars().count());
    value
        .as_array()
        .filter(|texts| (1..=MAX_TEXTS).contains(&texts.len()))
        .and_then(|texts| {
            let texts = texts.iter().map(|text| text.as_str().filter(is_valid));
            texts.map(|text| text.map(str::to_owned)).collect()
        })
        .ok_or_else(|| {
            format!("`{key}` must be a list of 1 to {MAX_TEXTS} texts with up to {MAX_TEXT_CHARS} characters")
        })
}

fn positions(event: &Map<String, Value>, objects: usize) -> Result<Vec<u64>, String> {
    let Some(value) = event.get("positions") else {
        return Ok(Vec::new());
    };
    let position = |value: &Value| value.as_u64().filter(|position| *position >= 1);
    value
        .as_array()
        .filter(|positions| positions.len() == objects)
        .and_then(|positions| positions.iter().map(position).collect())
        .ok_or_else(|| "`positions` must have a number from 1 on for every object".to_owned())
}

/// Returns the first of the searches that led to `event`, and all of them if there are several.
///
/// A purchase has them in `objectData`, because every object can come from another search.
fn query_ids(event: &Map<String, Value>) -> Result<(Option<String>, Vec<String>), String> {
    let objects = event.get("objectData").and_then(Value::as_array);
    let of_objects = objects.into_iter().flatten();
    let mut ids: Vec<String> = Vec::new();
    for id in event
        .get("queryID")
        .into_iter()
        .chain(of_objects.filter_map(|data| data.get("queryID")))
    {
        let id = id
            .as_str()
            .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or("`queryID` must have 32 hexadecimal digits")?;
        if !ids.iter().any(|known| known == id) {
            ids.push(id.to_owned());
        }
    }
    let first = ids.first().cloned();
    if ids.len() < 2 {
        ids.clear();
    }
    Ok((first, ids))
}

/// Joins `filters` such as `brand%3AApple`, as `search-insights` sends them.
fn describe_filters(filters: &[String]) -> String {
    let decoded: Vec<String> = filters
        .iter()
        .map(|filter| percent_decode_component(filter))
        .collect();
    decoded.join(" AND ")
}

fn number(value: &Value) -> Result<f64, String> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|number| number.is_finite())
        .ok_or_else(|| "`value` must be a number".to_owned())
}

fn currency(value: &Value) -> Result<String, String> {
    value
        .as_str()
        .filter(|code| code.len() == 3 && code.bytes().all(|byte| byte.is_ascii_alphabetic()))
        .map(str::to_ascii_uppercase)
        .ok_or_else(|| "`currency` must have 3 letters".to_owned())
}

fn client_time(value: &Value) -> Result<Timestamp, String> {
    value
        .as_u64()
        .filter(|ms| *ms <= MAX_TIMESTAMP)
        .map(Timestamp)
        .ok_or_else(|| "`timestamp` must be in milliseconds since 1970".to_owned())
}

/// Returns the token of an event, which `search-insights` also takes as a number.
fn user_token(value: &Value) -> Option<String> {
    let token = match value {
        Value::Number(number) => number.to_string(),
        value => value.as_str()?.to_owned(),
    };
    valid_user_token(&token).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(serde::Deserialize)]
    struct Cases {
        accepted: Vec<Accepted>,
        refused: Vec<Refused>,
    }

    #[derive(serde::Deserialize)]
    struct Accepted {
        events: Value,
        records: Value,
    }

    #[derive(serde::Deserialize)]
    struct Refused {
        body: Value,
        reason: String,
    }

    #[test]
    fn reads_the_events_that_all_implementations_share() {
        let cases = include_str!("../../../sdks/testdata/events.json");
        let cases: Cases = serde_json::from_str(cases).unwrap();
        for Accepted { events, records } in cases.accepted {
            let parsed = parse_events(&json!({ "events": events })).unwrap();
            let parsed: Vec<_> = parsed.into_iter().map(|(_, event)| event).collect();
            assert_eq!(serde_json::to_value(parsed).unwrap(), records);
        }
        for Refused { body, reason } in cases.refused {
            assert_eq!(parse_events(&body).unwrap_err(), reason, "{body}");
        }
        let event = json!({ "eventType": "instantsearch" });
        let too_many = json!({ "events": vec![event; MAX_EVENTS + 1] });
        assert!(parse_events(&too_many).is_err());
    }
}
