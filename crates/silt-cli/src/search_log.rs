#![forbid(unsafe_code)]
//! Search log of `silt serve`: one line of JSON for every search.
//!
//! Lines are written before the response is sent, because a container may get no CPU time after it.

use std::fmt;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result};
use serde::Serialize;
use silt_engine::{MAX_LOG_TEXT_BYTES, Query, SearchLogRecord, SearchResponse};

use crate::events::EventRecord;
use crate::serve::RequestError;
use crate::timestamp::Timestamp;

/// Longest user token, as in the Insights API of Algolia.
const MAX_USER_TOKEN_BYTES: usize = 128;
/// Limits of Algolia for `analyticsTags`.
const MAX_TAGS: usize = 10;
const MAX_TAG_CHARS: usize = 100;

/// File or stream that gets a line of JSON for every search.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct SearchLog {
    out: Mutex<Box<dyn Write + Send>>,
    /// Whether the last line could not be written.
    has_failed: AtomicBool,
}

impl fmt::Debug for SearchLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchLog").finish_non_exhaustive()
    }
}

/// Where the search log goes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) enum LogTarget {
    Stdout,
    File(PathBuf),
}

impl From<PathBuf> for LogTarget {
    fn from(path: PathBuf) -> Self {
        if path == Path::new("-") {
            Self::Stdout
        } else {
            Self::File(path)
        }
    }
}

impl fmt::Display for LogTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stdout => f.write_str("standard output"),
            Self::File(path) => path.display().fmt(f),
        }
    }
}

impl SearchLog {
    /// Opens `target`. A file keeps what it has, and only its owner can read a new one.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened.
    pub(crate) fn open(target: &LogTarget) -> Result<Self> {
        let LogTarget::File(path) = target else {
            return Ok(Self::new(io::stdout()));
        };
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options
            .open(path)
            .with_context(|| format!("failed to open the search log `{}`", path.display()))?;
        Ok(Self::new(file))
    }

    pub(crate) fn new(out: impl Write + Send + 'static) -> Self {
        Self {
            out: Mutex::new(Box::new(out)),
            has_failed: AtomicBool::new(false),
        }
    }

    /// Writes a line for each of `lines`. Searches go on without a log if that fails, for example because
    /// the disk is full.
    fn write(&self, lines: impl IntoIterator<Item: Serialize>) {
        let written = to_json_lines(lines).and_then(|lines| {
            let mut out = self.out.lock().unwrap_or_else(PoisonError::into_inner);
            // One write for all lines, so that those of several processes do not mix.
            out.write_all(&lines)?;
            out.flush()
        });
        match written {
            Ok(()) => self.has_failed.store(false, Ordering::Relaxed),
            Err(err) => {
                if !self.has_failed.swap(true, Ordering::Relaxed) {
                    let _ = writeln!(
                        io::stderr(),
                        "warning: searches are missing in the search log: {err}"
                    );
                }
            }
        }
    }
}

/// The search log and what a request says about who searches. There is no log if that is switched off,
/// or if the request must not be in it.
#[derive(Debug, Clone, Default)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct RequestLog<'a> {
    log: Option<&'a SearchLog>,
    user_token: Option<&'a str>,
    trace_id: Option<&'a str>,
    tags: Vec<String>,
}

#[derive(Serialize)]
struct SearchLine<'a> {
    time: Timestamp,
    severity: &'static str,
    #[serde(flatten)]
    record: SearchLogRecord,
    index: &'a str,
    status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    duration_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user_token: Option<&'a str>,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    tags: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<&'a str>,
}

#[derive(Serialize)]
struct EventLine<'a> {
    time: Timestamp,
    severity: &'static str,
    #[serde(flatten)]
    record: EventRecord,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_id: Option<&'a str>,
}

fn to_json_lines(lines: impl IntoIterator<Item: Serialize>) -> io::Result<Vec<u8>> {
    let mut json = Vec::new();
    for line in lines {
        serde_json::to_writer(&mut json, &line)?;
        json.push(b'\n');
    }
    Ok(json)
}

impl<'a> RequestLog<'a> {
    pub(crate) fn new(
        log: Option<&'a SearchLog>,
        user_token: Option<&'a str>,
        trace_id: Option<&'a str>,
    ) -> Self {
        Self {
            log,
            user_token: user_token.and_then(valid_user_token),
            trace_id,
            tags: Vec::new(),
        }
    }

    /// Returns the log for one search of the request, which can name a user and tags of its own.
    pub(crate) fn for_search<'b>(
        &self,
        wants_log: bool,
        user_token: Option<&'b str>,
        tags: Vec<String>,
    ) -> RequestLog<'b>
    where
        'a: 'b,
    {
        let short = |tag: &String| !tag.is_empty() && tag.chars().count() <= MAX_TAG_CHARS;
        RequestLog {
            log: self.log.filter(|_| wants_log),
            user_token: user_token.and_then(valid_user_token).or(self.user_token),
            trace_id: self.trace_id,
            tags: tags.into_iter().filter(short).take(MAX_TAGS).collect(),
        }
    }

    /// Logs that `query` found `response` in `index` after `elapsed`.
    pub(crate) fn success(
        &self,
        index: &str,
        query: &Query,
        response: &SearchResponse,
        elapsed: Duration,
    ) {
        if let Some(log) = self.log {
            let line = self.line(index, SearchLogRecord::new(query, Some(response)));
            log.write([SearchLine {
                duration_ms: Some(rounded_ms(elapsed)),
                ..line
            }]);
        }
    }

    /// Logs that a search in `index` failed with `error`. Without a `query`, it could not be read.
    pub(crate) fn failure(&self, index: &str, query: Option<&Query>, error: &RequestError) {
        if let Some(log) = self.log {
            let (status, _, message) = error;
            let unread = Query::default();
            let record = SearchLogRecord::new(query.unwrap_or(&unread), None);
            log.write([SearchLine {
                severity: if *status >= 500 { "ERROR" } else { "WARNING" },
                status: *status,
                error: Some(prefix(message)),
                ..self.line(index, record)
            }]);
        }
    }

    /// Tells if anything is logged.
    pub(crate) const fn is_open(&self) -> bool {
        self.log.is_some()
    }

    /// Logs what users did after their searches.
    pub(crate) fn events(&self, events: impl IntoIterator<Item = EventRecord>) {
        if let Some(log) = self.log {
            let time = Timestamp::now();
            log.write(events.into_iter().map(|mut record| {
                if record.user_token.is_none() {
                    record.user_token = self.user_token.map(str::to_owned);
                }
                EventLine {
                    time,
                    severity: "INFO",
                    record,
                    trace_id: self.trace_id,
                }
            }));
        }
    }

    fn line<'b>(&'b self, index: &'b str, record: SearchLogRecord) -> SearchLine<'b> {
        SearchLine {
            time: Timestamp::now(),
            severity: "INFO",
            record,
            index: prefix(index),
            status: 200,
            duration_ms: None,
            error: None,
            user_token: self.user_token,
            tags: &self.tags,
            trace_id: self.trace_id,
        }
    }
}

/// Returns `elapsed` in milliseconds with three decimals.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn rounded_ms(elapsed: Duration) -> f64 {
    (elapsed.as_secs_f64() * 1_000_000.0).round() / 1_000.0
}

/// Returns `token` if it has only characters that Algolia allows. Others, such as those of an e-mail
/// address, are a sign that it tells who the user is.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn valid_user_token(token: &str) -> Option<&str> {
    let is_allowed =
        |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'=' | b'/' | b'+' | b'-');
    ((1..=MAX_USER_TOKEN_BYTES).contains(&token.len()) && token.bytes().all(is_allowed))
        .then_some(token)
}

/// Returns the trace ID in the value of a `traceparent` or `X-Cloud-Trace-Context` header, by which a
/// line can be found from the request log of the platform.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn parse_trace_id(value: &str) -> Option<&str> {
    let is_id = |part: &&str| {
        part.len() == 32
            && part.bytes().all(|byte| byte.is_ascii_hexdigit())
            && part.bytes().any(|byte| byte != b'0')
    };
    value.split(['-', '/', ';']).take(2).find(is_id)
}

/// Returns as much of `text` as a line may have.
fn prefix(text: &str) -> &str {
    text.get(..text.floor_char_boundary(MAX_LOG_TEXT_BYTES))
        .unwrap_or("")
}

#[cfg(test)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) mod tests {
    use std::sync::Arc;

    use serde_json::{Value, json};

    use super::*;

    /// Output whose content a test can read while a log writes to it.
    #[derive(Debug, Clone, Default)]
    pub(crate) struct SharedOutput(Arc<Mutex<Vec<u8>>>);

    impl SharedOutput {
        /// Returns the lines since the last call without `time` and `duration_ms`, which are never the same.
        pub(crate) fn take_lines(&self) -> Vec<Value> {
            let bytes = std::mem::take(&mut *self.0.lock().unwrap());
            let text = String::from_utf8(bytes).unwrap();
            assert!(text.is_empty() || text.ends_with('\n'), "{text}");
            text.lines()
                .map(|line| {
                    let mut line: Value = serde_json::from_str(line).unwrap();
                    let fields = line.as_object_mut().unwrap();
                    let time = fields.remove("time").unwrap();
                    assert!(time.as_str().unwrap().parse::<Timestamp>().is_ok());
                    let duration = fields.remove("duration_ms");
                    assert!(duration.is_none_or(|ms| ms.is_f64()));
                    line
                })
                .collect()
        }
    }

    impl Write for SharedOutput {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn user_tokens_that_can_name_a_person_are_dropped() {
        for valid in ["anonymous-1b4e28ba", "user_42", "a+b/c=="] {
            assert_eq!(valid_user_token(valid), Some(valid));
        }
        for invalid in ["", "taro@example.com", "山田", "a b", &"x".repeat(129)] {
            assert_eq!(valid_user_token(invalid), None);
        }
    }

    #[test]
    fn trace_ids_come_from_both_headers() {
        let id = "4bf92f3577b34da6a3ce929d0e0e4736";
        for header in [
            format!("00-{id}-00f067aa0ba902b7-01"),
            format!("{id}/67667974448284343;o=1"),
            id.to_owned(),
        ] {
            assert_eq!(parse_trace_id(&header), Some(id));
        }
        let zeros = format!("00-{}-00f067aa0ba902b7-01", "0".repeat(32));
        for header in ["", "00-4bf9-00f067aa0ba902b7-01", "x", zeros.as_str()] {
            assert_eq!(parse_trace_id(header), None);
        }
    }

    #[test]
    fn a_log_that_cannot_be_written_is_no_error() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::StorageFull.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let log = SearchLog::new(Full);
        log.write([json!({})]);
        assert!(log.has_failed.load(Ordering::Relaxed));
    }

    #[test]
    fn failures_have_a_reason_of_limited_length() {
        let output = SharedOutput::default();
        let log = SearchLog::new(output.clone());
        let log = RequestLog::new(Some(&log), Some("taro@example.com"), None);
        log.failure(
            "shop",
            None,
            &(503, "Service Unavailable", "x".repeat(5_000)),
        );
        let expected = json!({
            "severity": "ERROR", "event": "search", "query": "", "query_normalized": "",
            "offset": 0, "limit": 20, "index": "shop", "status": 503,
            "silt_version": env!("CARGO_PKG_VERSION"),
            "error": "x".repeat(MAX_LOG_TEXT_BYTES),
        });
        assert_eq!(output.take_lines(), [expected]);

        let tags = vec!["web".to_owned(), String::new(), "x".repeat(101)];
        let quiet = log.for_search(false, None, Vec::new());
        quiet.failure("shop", None, &(400, "Bad Request", String::new()));
        assert_eq!(output.take_lines(), [Value::Null; 0]);
        let tagged = log.for_search(true, Some("user-1"), tags);
        assert_eq!(
            (tagged.user_token, tagged.tags),
            (Some("user-1"), vec!["web".to_owned()])
        );
    }
}
