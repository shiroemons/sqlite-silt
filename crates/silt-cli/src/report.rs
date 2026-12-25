#![forbid(unsafe_code)]
//! `silt report`: what users searched for, found, and clicked, according to search logs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use silt_engine::types::u64_to_f64;

use crate::timestamp::Timestamp;

/// Longest time between two requests of a user who is still typing.
///
/// The texts are not compared, because the conversion from kana to kanji changes all of it.
const MAX_TYPING_PAUSE_MS: u64 = 4_000;
/// Longest time after which a request for the same text still belongs to the same search. It has another
/// page, filter, or order.
const MAX_REFINEMENT_PAUSE_MS: u64 = 30 * 60 * 1_000;

#[derive(Debug, clap::Args)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct ReportArgs {
    /// Search logs (`silt serve --search-log`), or `-` for standard input.
    #[arg(required = true, value_name = "LOG")]
    logs: Vec<PathBuf>,
    /// Only count what happened in the index with this alias.
    #[arg(long)]
    index: Option<String>,
    /// Longest length of each list of queries.
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
}

/// Reads the logs in `args` and prints what they tell about the searches.
///
/// # Errors
/// Returns an error if a log cannot be read or the report cannot be printed.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn cmd_report(args: &ReportArgs, out: &mut impl Write) -> Result<()> {
    let mut log = Log::default();
    for path in &args.logs {
        let read = if path == Path::new("-") {
            log.read(io::stdin().lock(), args.index.as_deref())
        } else {
            let file = File::open(path)
                .with_context(|| format!("failed to open the search log `{}`", path.display()))?;
            log.read(BufReader::new(file), args.index.as_deref())
        };
        read.with_context(|| format!("failed to read the search log `{}`", path.display()))?;
    }
    let report = log.into_report(args.top);
    if args.json {
        writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
    } else {
        report.print(out)?;
    }
    Ok(())
}

/// Keys of a line that matter here. Numbers are `f64`, because Cloud Logging makes them that.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Line {
    time: String,
    event: String,
    index: String,
    query: String,
    query_normalized: String,
    query_id: Option<String>,
    query_ids: Vec<String>,
    total_hits: Option<f64>,
    offset: f64,
    duration_ms: Option<f64>,
    error: Option<String>,
    user_token: Option<String>,
    positions: Vec<f64>,
}

/// A successful request for hits.
#[derive(Debug)]
struct Request {
    time: Timestamp,
    index: Rc<str>,
    user: Option<Rc<str>>,
    /// Text by which queries are counted.
    query: Rc<str>,
    /// Text that the user typed.
    typed: Rc<str>,
    query_id: Option<Rc<str>>,
    found_nothing: bool,
    is_first_page: bool,
}

/// What a log has, before requests are put together to searches.
#[derive(Debug, Default)]
struct Log {
    /// Every text once, because most of them repeat.
    texts: HashSet<Rc<str>>,
    requests: Vec<Request>,
    clicked_ids: Vec<Rc<str>>,
    converted_ids: Vec<Rc<str>>,
    positions: Vec<f64>,
    durations_ms: Vec<f64>,
    indexes: BTreeMap<String, u64>,
    errors: HashMap<String, u64>,
    period: Option<(Timestamp, Timestamp)>,
    skipped_lines: u64,
}

/// One or more requests with which a user searched for one thing.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each one is a fact of its own that the report counts"
)]
struct Search {
    last_time: Timestamp,
    query: Rc<str>,
    typed: Rc<str>,
    found_nothing: bool,
    has_id: bool,
    is_clicked: bool,
    is_converted: bool,
}

impl Log {
    fn read(&mut self, mut input: impl BufRead, index: Option<&str>) -> io::Result<()> {
        let mut bytes = Vec::new();
        while input.read_until(b'\n', &mut bytes)? > 0 {
            if !bytes.trim_ascii().is_empty() && !self.add(&bytes, index) {
                self.skipped_lines = self.skipped_lines.saturating_add(1);
            }
            bytes.clear();
        }
        Ok(())
    }

    /// Adds a line, and returns whether it is one of a search log.
    fn add(&mut self, line: &[u8], index: Option<&str>) -> bool {
        let Ok(line) = serde_json::from_slice::<Line>(line) else {
            return false;
        };
        let Ok(time) = line.time.parse::<Timestamp>() else {
            return false;
        };
        if !matches!(
            line.event.as_str(),
            "search" | "click" | "conversion" | "view"
        ) {
            return false;
        }
        if index.is_some_and(|index| index != line.index) {
            return true;
        }
        let (start, end) = self.period.unwrap_or((time, time));
        self.period = Some((start.min(time), end.max(time)));
        match line.event.as_str() {
            "search" => self.add_search(time, line),
            "click" => {
                self.positions.extend(&line.positions);
                let ids = self.ids_of(line);
                self.clicked_ids.extend(ids);
            }
            "conversion" => {
                let ids = self.ids_of(line);
                self.converted_ids.extend(ids);
            }
            _ => {}
        }
        true
    }

    fn add_search(&mut self, time: Timestamp, line: Line) {
        if let Some(error) = line.error {
            count(&mut self.errors, error);
            return;
        }
        let requests = self.indexes.entry(line.index.clone()).or_default();
        *requests = requests.saturating_add(1);
        self.durations_ms.extend(line.duration_ms);
        let request = Request {
            time,
            index: self.share(line.index),
            user: line.user_token.map(|user| self.share(user)),
            query: self.share(line.query_normalized),
            typed: self.share(line.query.trim().to_owned()),
            query_id: line.query_id.map(|id| self.share(id)),
            found_nothing: line.total_hits == Some(0.0),
            is_first_page: line.offset <= 0.0,
        };
        self.requests.push(request);
    }

    /// Returns the IDs of the searches that led to the event in `line`.
    fn ids_of(&mut self, line: Line) -> Vec<Rc<str>> {
        let ids = line.query_id.into_iter().chain(line.query_ids);
        ids.map(|id| self.share(id)).collect()
    }

    fn share(&mut self, text: String) -> Rc<str> {
        if let Some(known) = self.texts.get(text.as_str()) {
            return Rc::clone(known);
        }
        let text: Rc<str> = text.into();
        self.texts.insert(Rc::clone(&text));
        text
    }

    fn into_report(mut self, top: usize) -> Report {
        // Exports of Cloud Logging start with the last line, and several logs can overlap.
        self.requests.sort_by_key(|request| request.time);
        let users: HashSet<_> = self
            .requests
            .iter()
            .filter_map(|request| request.user.clone())
            .collect();
        let requests = to_u64(self.requests.len());
        let (searches, further_pages) = self.searches();

        let (with_text, without_text): (Vec<_>, Vec<_>) = searches
            .into_iter()
            .partition(|search| !search.query.is_empty());
        let mut queries: HashMap<Rc<str>, QueryCounts> = HashMap::new();
        let mut total = QueryCounts::default();
        for search in &with_text {
            total.add(search);
            queries
                .entry(Rc::clone(&search.query))
                .or_default()
                .add(search);
        }

        let share = |count| rate(count, total.searches);
        let share_of_tracked = |count| rate(count, total.with_id);
        self.durations_ms.sort_by(f64::total_cmp);
        let position_count = to_u64(self.positions.len());
        let positions: f64 = self.positions.iter().sum();
        Report {
            from: self.period.map(|(start, _)| start),
            to: self.period.map(|(_, end)| end),
            requests,
            requests_by_index: self.indexes,
            users: to_u64(users.len()),
            searches: total.searches,
            searches_without_text: to_u64(without_text.len()),
            further_pages,
            failed_requests: self.errors.values().sum(),
            searches_without_results: total.without_results,
            no_results_rate: share(total.without_results),
            searches_with_id: total.with_id,
            clicked_searches: total.clicked,
            click_through_rate: share_of_tracked(total.clicked),
            average_click_position: (position_count > 0)
                .then(|| rounded(positions / u64_to_f64(position_count))),
            converted_searches: total.converted,
            conversion_rate: share_of_tracked(total.converted),
            duration_ms: Percentiles::of(&self.durations_ms),
            top_queries: list(&queries, top, |counts| counts.searches),
            queries_without_results: list(&queries, top, |counts| counts.without_results),
            queries_without_clicks: list(&queries, top, |counts| {
                if counts.clicked == 0 && counts.without_results < counts.searches {
                    counts.with_id
                } else {
                    0
                }
            }),
            errors: errors(self.errors, top),
            skipped_lines: self.skipped_lines,
        }
    }

    /// Puts the requests of each user together to searches. Also returns how many asked for further pages.
    fn searches(&self) -> (Vec<Search>, u64) {
        let mut searches: Vec<Search> = Vec::new();
        let mut last_of_user: HashMap<(&str, &str), usize> = HashMap::new();
        let mut search_of_id: HashMap<&str, usize> = HashMap::new();
        let mut further_pages = 0_u64;
        for request in &self.requests {
            let user = request.user.as_deref().map(|user| (&*request.index, user));
            let last = user.and_then(|user| last_of_user.get(&user).copied());
            let continued = last.filter(|last| {
                searches.get(*last).is_some_and(|search| {
                    let pause = request.time.ms_since(search.last_time);
                    let is_same = search.query == request.query;
                    (is_same && pause <= MAX_REFINEMENT_PAUSE_MS)
                        || (request.is_first_page && pause <= MAX_TYPING_PAUSE_MS)
                })
            });
            if !request.is_first_page {
                further_pages = further_pages.saturating_add(1);
                if continued.is_none() {
                    // The first page is not in the log or cannot be told, so this is no new search.
                    continue;
                }
            }
            let position = continued.unwrap_or(searches.len());
            if let Some(search) = continued.and_then(|position| searches.get_mut(position)) {
                search.last_time = request.time;
                if request.is_first_page {
                    search.query = Rc::clone(&request.query);
                    search.typed = Rc::clone(&request.typed);
                    search.found_nothing = request.found_nothing;
                }
                search.has_id |= request.query_id.is_some();
            } else {
                searches.push(Search {
                    last_time: request.time,
                    query: Rc::clone(&request.query),
                    typed: Rc::clone(&request.typed),
                    found_nothing: request.found_nothing,
                    has_id: request.query_id.is_some(),
                    is_clicked: false,
                    is_converted: false,
                });
            }
            if let Some(user) = user {
                last_of_user.insert(user, position);
            }
            if let Some(id) = &request.query_id {
                search_of_id.insert(id, position);
            }
        }
        for id in &self.clicked_ids {
            let search = search_of_id.get(&**id);
            if let Some(search) = search.and_then(|position| searches.get_mut(*position)) {
                search.is_clicked = true;
            }
        }
        for id in &self.converted_ids {
            let search = search_of_id.get(&**id);
            if let Some(search) = search.and_then(|position| searches.get_mut(*position)) {
                search.is_converted = true;
            }
        }
        (searches, further_pages)
    }
}

/// Numbers of the searches for one query, or for all of them.
#[derive(Debug, Default)]
struct QueryCounts {
    searches: u64,
    without_results: u64,
    with_id: u64,
    clicked: u64,
    converted: u64,
    spellings: HashMap<Rc<str>, u64>,
}

impl QueryCounts {
    fn add(&mut self, search: &Search) {
        for (counter, counts) in [
            (&mut self.searches, true),
            (&mut self.without_results, search.found_nothing),
            (&mut self.with_id, search.has_id),
            (&mut self.clicked, search.is_clicked),
            (&mut self.converted, search.is_converted),
        ] {
            *counter = counter.saturating_add(counts.into());
        }
        count(&mut self.spellings, Rc::clone(&search.typed));
    }
}

/// What the logs tell about the searches. Rates are between 0 and 1, or `null` if there is nothing to
/// count.
#[derive(Debug, Serialize)]
struct Report {
    from: Option<Timestamp>,
    to: Option<Timestamp>,
    requests: u64,
    requests_by_index: BTreeMap<String, u64>,
    users: u64,
    /// Searches with a text. All requests with which a user typed it are one search.
    searches: u64,
    searches_without_text: u64,
    further_pages: u64,
    failed_requests: u64,
    searches_without_results: u64,
    no_results_rate: Option<f64>,
    /// Searches whose clicks can be known.
    searches_with_id: u64,
    clicked_searches: u64,
    click_through_rate: Option<f64>,
    average_click_position: Option<f64>,
    converted_searches: u64,
    conversion_rate: Option<f64>,
    duration_ms: Option<Percentiles>,
    top_queries: Vec<QueryReport>,
    queries_without_results: Vec<QueryReport>,
    queries_without_clicks: Vec<QueryReport>,
    errors: Vec<ErrorReport>,
    skipped_lines: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
struct QueryReport {
    /// The most frequent spelling.
    query: String,
    searches: u64,
    without_results: u64,
    with_id: u64,
    clicked: u64,
    click_through_rate: Option<f64>,
}

#[derive(Debug, Serialize)]
struct ErrorReport {
    error: String,
    requests: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
struct Percentiles {
    p50: f64,
    p95: f64,
    p99: f64,
}

impl Percentiles {
    /// Returns the smallest of the `sorted` values that is not exceeded by 50, 95, and 99 percent.
    fn of(sorted: &[f64]) -> Option<Self> {
        let percentile = |percent: usize| {
            let rank = sorted.len().saturating_mul(percent).div_ceil(100);
            sorted.get(rank.saturating_sub(1)).copied()
        };
        Some(Self {
            p50: percentile(50)?,
            p95: percentile(95)?,
            p99: percentile(99)?,
        })
    }
}

/// Returns the queries with the largest `rank`, without those where it is 0.
fn list(
    queries: &HashMap<Rc<str>, QueryCounts>,
    top: usize,
    rank: impl Fn(&QueryCounts) -> u64,
) -> Vec<QueryReport> {
    let mut ranked: Vec<_> = queries
        .iter()
        .map(|(query, counts)| (rank(counts), query, counts))
        .filter(|(rank, _, _)| *rank > 0)
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let report = |(_, query, counts): (u64, &Rc<str>, &QueryCounts)| {
        let spellings = counts.spellings.iter();
        let most_frequent = spellings.max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)));
        QueryReport {
            query: most_frequent.map_or(query, |(typed, _)| typed).to_string(),
            searches: counts.searches,
            without_results: counts.without_results,
            with_id: counts.with_id,
            clicked: counts.clicked,
            click_through_rate: rate(counts.clicked, counts.with_id),
        }
    };
    ranked.into_iter().take(top).map(report).collect()
}

fn errors(errors: HashMap<String, u64>, top: usize) -> Vec<ErrorReport> {
    let mut errors: Vec<_> = errors
        .into_iter()
        .map(|(error, requests)| ErrorReport { error, requests })
        .collect();
    errors.sort_by(|a, b| {
        let by_count = b.requests.cmp(&a.requests);
        by_count.then_with(|| a.error.cmp(&b.error))
    });
    errors.truncate(top);
    errors
}

fn count<K: Eq + std::hash::Hash>(counts: &mut HashMap<K, u64>, key: K) {
    let count = counts.entry(key).or_default();
    *count = count.saturating_add(1);
}

fn to_u64(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

fn rate(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| rounded(u64_to_f64(part) / u64_to_f64(whole)))
}

/// Drops digits that would only make the report harder to read.
fn rounded(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn percent(rate: Option<f64>) -> String {
    rate.map_or_else(|| "-".to_owned(), |rate| format!("{:.1}%", rate * 100.0))
}

/// Replaces characters with which a user could change what the terminal shows.
fn printable(text: &str) -> String {
    text.replace(char::is_control, "\u{fffd}")
}

impl Report {
    fn print(&self, out: &mut impl Write) -> io::Result<()> {
        let (Some(from), Some(to)) = (self.from, self.to) else {
            return writeln!(
                out,
                "There are no searches in the log ({} lines were skipped).",
                self.skipped_lines
            );
        };
        writeln!(out, "Period           {from} to {to}")?;
        let indexes = self.requests_by_index.iter();
        let indexes: Vec<_> = indexes
            .map(|(index, requests)| format!("{} ({requests})", printable(index)))
            .collect();
        writeln!(
            out,
            "Requests         {}: {}",
            self.requests,
            indexes.join(", ")
        )?;
        writeln!(out, "Users            {}", self.users)?;
        writeln!(out, "Searches         {}", self.searches)?;
        writeln!(
            out,
            "  no results     {} ({})",
            self.searches_without_results,
            percent(self.no_results_rate)
        )?;
        writeln!(
            out,
            "  clicked        {} of {} with an ID ({})",
            self.clicked_searches,
            self.searches_with_id,
            percent(self.click_through_rate)
        )?;
        if let Some(position) = self.average_click_position {
            writeln!(out, "                 at position {position:.1} on average")?;
        }
        writeln!(
            out,
            "  converted      {} of {} with an ID ({})",
            self.converted_searches,
            self.searches_with_id,
            percent(self.conversion_rate)
        )?;
        writeln!(out, "Without a text   {}", self.searches_without_text)?;
        writeln!(out, "Further pages    {}", self.further_pages)?;
        writeln!(out, "Failed requests  {}", self.failed_requests)?;
        if let Some(Percentiles { p50, p95, p99 }) = self.duration_ms {
            writeln!(
                out,
                "Duration         p50 {p50} ms, p95 {p95} ms, p99 {p99} ms"
            )?;
        }
        if self.skipped_lines > 0 {
            writeln!(out, "Skipped lines    {}", self.skipped_lines)?;
        }
        if self.users == 0 && self.requests > 0 {
            writeln!(
                out,
                "\nNo request has a user token, so every one counts as a search, even while users type."
            )?;
        }
        print_queries(out, "Most frequent queries", &self.top_queries)?;
        print_queries(
            out,
            "Queries without results",
            &self.queries_without_results,
        )?;
        print_queries(out, "Queries without clicks", &self.queries_without_clicks)?;
        if !self.errors.is_empty() {
            writeln!(out, "\nErrors\n  requests  error")?;
            for ErrorReport { error, requests } in &self.errors {
                writeln!(out, "  {requests:>8}  {}", printable(error))?;
            }
        }
        Ok(())
    }
}

fn print_queries(out: &mut impl Write, title: &str, queries: &[QueryReport]) -> io::Result<()> {
    if queries.is_empty() {
        return Ok(());
    }
    // The queries come last, because characters of Japanese take two columns in a terminal.
    writeln!(out, "\n{title}\n  searches  no results  clicked  query")?;
    for query in queries {
        writeln!(
            out,
            "  {:>8}  {:>10}  {:>7}  {}",
            query.searches,
            query.without_results,
            percent(query.click_through_rate),
            printable(&query.query)
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const START: u64 = 1_798_156_800_000;

    /// Returns a line for something that happened `seconds` after the start of the log.
    fn line(seconds: u64, event: &str, index: &str, fields: &Value) -> Value {
        let time = Timestamp(START.saturating_add(seconds.saturating_mul(1_000))).to_string();
        let mut line = json!({ "time": time, "event": event, "index": index });
        let fields = fields.as_object().unwrap().clone();
        line.as_object_mut().unwrap().extend(fields);
        line
    }

    fn search(seconds: u64, user: Option<&str>, query: &str, hits: u64, id: Option<&str>) -> Value {
        let fields = json!({
            "query": query, "query_normalized": silt_engine::text::normalize_text(query),
            "total_hits": hits, "offset": 0, "duration_ms": 1.0, "user_token": user, "query_id": id,
        });
        line(seconds, "search", "shop", &fields)
    }

    fn report_of(lines: &[Value], index: Option<&str>) -> Report {
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        let mut log = Log::default();
        log.read(text.join("\n").as_bytes(), index).unwrap();
        log.into_report(10)
    }

    fn queries(list: &[QueryReport]) -> Vec<(&str, u64)> {
        list.iter()
            .map(|query| (query.query.as_str(), query.searches))
            .collect()
    }

    #[test]
    fn requests_while_a_user_types_are_one_search() {
        let user = Some("a");
        let mut lines = vec![
            search(0, user, "", 50, None),
            search(1, user, "とう", 9, None),
            search(2, user, "とうき", 0, None),
            search(5, user, "陶器", 3, None),
            // Another user at the same time, and one who types something else after a pause.
            search(3, Some("b"), "マグ", 2, None),
            search(10, user, "ﾏｸﾞ", 2, None),
            // The first request after a pause deletes the text.
            search(60, user, "マ", 5, None),
            search(61, user, "", 50, None),
        ];
        // Exports can have the last line first.
        lines.reverse();
        let report = report_of(&lines, None);
        assert_eq!((report.requests, report.users), (8, 2));
        assert_eq!((report.searches, report.searches_without_text), (3, 1));
        assert_eq!(report.searches_without_results, 0);
        assert_eq!(queries(&report.top_queries), [("マグ", 2), ("陶器", 1)]);
    }

    #[test]
    fn requests_without_a_user_are_not_put_together() {
        let lines = [
            search(0, None, "マ", 5, None),
            search(1, None, "マグ", 0, None),
        ];
        let report = report_of(&lines, None);
        assert_eq!((report.searches, report.users), (2, 0));
        assert_eq!(report.no_results_rate, Some(0.5));
        assert_eq!(queries(&report.queries_without_results), [("マグ", 1)]);
        let mut text = Vec::new();
        report.print(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("No request has a user token"), "{text}");
    }

    #[test]
    fn clicks_count_for_the_search_with_their_id() {
        let mut further_page = search(400, Some("a"), "マグ", 30, Some("page-2"));
        further_page["offset"] = json!(20);
        let mut unknown_page = search(400, Some("c"), "皿", 30, Some("page-3"));
        unknown_page["offset"] = json!(20.0);
        let event = |seconds, event, fields: Value| line(seconds, event, "shop", &fields);
        let lines = [
            search(0, Some("a"), "マグ", 30, Some("first")),
            // A filter gives a new ID, but it is still the same search.
            search(300, Some("a"), "マグ", 30, Some("filtered")),
            further_page,
            unknown_page,
            search(0, Some("b"), "皿", 30, Some("plate")),
            search(0, Some("d"), "マグ", 30, Some("other")),
            event(
                305,
                "click",
                json!({ "query_id": "first", "positions": [1] }),
            ),
            event(
                405,
                "click",
                json!({ "query_id": "page-2", "positions": [24] }),
            ),
            event(405, "click", json!({ "query_id": "missing" })),
            event(406, "view", json!({ "query_id": "plate" })),
            event(
                500,
                "conversion",
                json!({ "query_id": "missing", "query_ids": ["missing", "page-2"] }),
            ),
        ];
        let report = report_of(&lines, None);
        assert_eq!((report.searches, report.further_pages), (3, 2));
        assert_eq!((report.searches_with_id, report.clicked_searches), (3, 1));
        assert_eq!(report.click_through_rate, Some(0.3333));
        assert_eq!(report.average_click_position, Some(12.5));
        assert_eq!(
            (report.converted_searches, report.conversion_rate),
            (1, Some(0.3333))
        );
        assert_eq!(queries(&report.queries_without_clicks), [("皿", 1)]);
        let top: Vec<_> = report
            .top_queries
            .iter()
            .map(|query| query.click_through_rate)
            .collect();
        assert_eq!(top, [Some(0.5), Some(0.0)]);
    }

    #[test]
    fn other_indexes_failures_and_broken_lines_are_kept_apart() {
        let failed = json!({ "query": "a", "error": "limit 500 exceeds\u{1b}[2J", "status": 400 });
        let lines = [
            search(0, None, "マグ", 1, None),
            line(1, "search", "shop", &failed),
            line(
                2,
                "search",
                "blog",
                &json!({ "query": "x", "query_normalized": "x" }),
            ),
            json!({ "event": "search" }),
            json!("text"),
            line(3, "startup", "shop", &json!({})),
        ];
        let report = report_of(&lines, Some("shop"));
        assert_eq!((report.requests, report.searches), (1, 1));
        assert_eq!((report.failed_requests, report.skipped_lines), (1, 3));
        assert_eq!(report.duration_ms, Percentiles::of(&[1.0]));
        assert_eq!(report.to, Some(Timestamp(START + 1_000)));
        let mut text = Vec::new();
        report.print(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("limit 500 exceeds\u{fffd}[2J"), "{text}");

        assert_eq!(report_of(&lines, None).requests_by_index.len(), 2);
        let empty = report_of(&[], None);
        assert_eq!((empty.no_results_rate, empty.duration_ms), (None, None));
        let mut text = Vec::new();
        empty.print(&mut text).unwrap();
        assert!(text.starts_with(b"There are no searches"));
    }

    #[test]
    fn percentiles_are_values_of_the_log() {
        let values: Vec<f64> = (1..=200).map(f64::from).collect();
        let expected = Percentiles {
            p50: 100.0,
            p95: 190.0,
            p99: 198.0,
        };
        assert_eq!(Percentiles::of(&values), Some(expected));
    }
}
