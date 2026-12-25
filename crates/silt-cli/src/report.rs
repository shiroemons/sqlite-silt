#![forbid(unsafe_code)]
//! `silt report`: what users searched for, found, and clicked, according to search logs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str::FromStr;

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};
use silt_engine::text::normalize_text;
use silt_engine::types::u64_to_f64;

use crate::timestamp::{MS_PER_DAY, Timestamp, UtcOffset};

/// Longest time between two requests of a user who is still typing.
///
/// The texts are not compared, because the conversion from kana to kanji changes all of it.
const MAX_TYPING_PAUSE_MS: u64 = 4_000;
/// Longest time after which a request for the same text still belongs to the same search. It has another
/// page, filter, or order. A search for another text within this time can be a second try.
const MAX_REFINEMENT_PAUSE_MS: u64 = 30 * 60 * 1_000;
/// Most days that the text shows. The JSON has all of them.
const MAX_PRINTED_DAYS: usize = 31;

#[derive(Debug, clap::Args)]
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) struct ReportArgs {
    /// Search logs (`silt serve --search-log`), or `-` for standard input.
    #[arg(required = true, value_name = "LOG")]
    logs: Vec<PathBuf>,
    /// Show the days, the clicked hits, and the next searches for this query only.
    #[arg(long, value_name = "TEXT")]
    query: Option<String>,
    /// Only count what happened in the index with this alias.
    #[arg(long)]
    index: Option<String>,
    /// Only count searches from this day on (`2026-12-18`), or of the last days or hours (`7d`, `24h`).
    #[arg(long, value_name = "DATE|DURATION")]
    since: Option<Bound>,
    /// Only count searches up to the end of this day, or up to some days or hours ago.
    #[arg(long, value_name = "DATE|DURATION")]
    until: Option<Bound>,
    /// Offset of your time from UTC, such as `+09:00` for Japan. It decides when a day starts.
    #[arg(
        long,
        value_name = "OFFSET",
        default_value = "Z",
        allow_hyphen_values = true
    )]
    utc_offset: UtcOffset,
    /// Longest length of each list.
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// Print JSON instead of text.
    #[arg(long)]
    json: bool,
}

/// Start or end of a period on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    /// Midnight of a day, as if local time were UTC.
    Day(Timestamp),
    Time(Timestamp),
    /// Milliseconds before now.
    Ago(u64),
}

impl FromStr for Bound {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        for (unit, ms) in [('d', MS_PER_DAY), ('h', 3_600_000)] {
            if let Some(number) = text.strip_suffix(unit) {
                let duration = number.parse().ok().and_then(|n: u64| n.checked_mul(ms));
                return duration.map(Self::Ago).ok_or("not a duration like 7d");
            }
        }
        format!("{text}T00:00:00Z")
            .parse()
            .map(Self::Day)
            .or_else(|_| text.parse().map(Self::Time))
            .map_err(|_| "not a day like 2026-12-18, or a duration like 7d or 24h")
    }
}

impl Bound {
    /// Returns when this starts, or with `is_end` when it ends.
    const fn resolve(self, is_end: bool, offset: UtcOffset, now: Timestamp) -> Timestamp {
        match self {
            Self::Day(day) if is_end => offset.to_utc(Timestamp(day.0.saturating_add(MS_PER_DAY))),
            Self::Day(day) => offset.to_utc(day),
            Self::Time(time) => time,
            Self::Ago(ms) => Timestamp(now.0.saturating_sub(ms)),
        }
    }
}

/// Which searches count.
#[derive(Debug, Default)]
struct Filter {
    index: Option<String>,
    since: Option<Timestamp>,
    until: Option<Timestamp>,
}

impl Filter {
    fn has_time(&self, time: Timestamp) -> bool {
        self.since.is_none_or(|since| since <= time) && self.until.is_none_or(|until| time < until)
    }
}

/// Reads the logs in `args` and prints what they tell about the searches.
///
/// # Errors
/// Returns an error if a log cannot be read or the report cannot be printed.
#[expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private binary module"
)]
pub(crate) fn cmd_report(args: ReportArgs, out: &mut impl Write) -> Result<()> {
    let offset = args.utc_offset;
    let now = Timestamp::now();
    let filter = Filter {
        index: args.index,
        since: args.since.map(|since| since.resolve(false, offset, now)),
        until: args.until.map(|until| until.resolve(true, offset, now)),
    };
    let is_empty = filter
        .since
        .zip(filter.until)
        .is_some_and(|(since, until)| since >= until);
    anyhow::ensure!(!is_empty, "`--until` has to be after `--since`");

    let mut log = Log::default();
    for path in &args.logs {
        let read = if path == Path::new("-") {
            log.read(io::stdin().lock(), &filter)
        } else {
            let file = File::open(path)
                .with_context(|| format!("failed to open the search log `{}`", path.display()))?;
            log.read(BufReader::new(file), &filter)
        };
        read.with_context(|| format!("failed to read the search log `{}`", path.display()))?;
    }
    let analysis = log.analyze(offset);
    if let Some(query) = &args.query {
        let details = analysis.details(query, args.top);
        if args.json {
            writeln!(out, "{}", serde_json::to_string_pretty(&details)?)?;
        } else {
            details.print(out)?;
        }
    } else {
        let report = analysis.report(args.top);
        if args.json {
            writeln!(out, "{}", serde_json::to_string_pretty(&report)?)?;
        } else {
            report.print(out, offset)?;
        }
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
    object_ids: Vec<String>,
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

#[derive(Debug, Clone)]
struct Click {
    object: Rc<str>,
    /// Position among all hits, from 1 on.
    position: Option<f64>,
}

/// Clicks or a conversion.
#[derive(Debug)]
struct Event {
    /// Searches that led to it.
    ids: Vec<Rc<str>>,
    is_conversion: bool,
    /// Clicked hits.
    clicks: Vec<Click>,
}

/// What a log has, before requests are put together to searches.
#[derive(Debug, Default)]
struct Log {
    /// Every text once, because most of them repeat.
    texts: HashSet<Rc<str>>,
    requests: Vec<Request>,
    events: Vec<Event>,
    durations_ms: Vec<f64>,
    indexes: BTreeMap<String, u64>,
    errors: HashMap<String, u64>,
    period: Option<(Timestamp, Timestamp)>,
    skipped_lines: u64,
}

/// One or more requests with which a user searched for one thing.
#[derive(Debug)]
struct Search {
    start: Timestamp,
    last_time: Timestamp,
    query: Rc<str>,
    typed: Rc<str>,
    found_nothing: bool,
    has_id: bool,
    clicks: Vec<Click>,
    is_converted: bool,
    /// Position of the next search of the same user.
    next: Option<usize>,
}

impl Log {
    fn read(&mut self, mut input: impl BufRead, filter: &Filter) -> io::Result<()> {
        let mut bytes = Vec::new();
        while input.read_until(b'\n', &mut bytes)? > 0 {
            if !bytes.trim_ascii().is_empty() && !self.add(&bytes, filter) {
                self.skipped_lines = self.skipped_lines.saturating_add(1);
            }
            bytes.clear();
        }
        Ok(())
    }

    /// Adds a line, and returns whether it is one of a search log.
    fn add(&mut self, line: &[u8], filter: &Filter) -> bool {
        let Ok(line) = serde_json::from_slice::<Line>(line) else {
            return false;
        };
        let Ok(time) = line.time.parse::<Timestamp>() else {
            return false;
        };
        let is_other_index = filter
            .index
            .as_ref()
            .is_some_and(|index| *index != line.index);
        match line.event.as_str() {
            "search" | "click" | "conversion" | "view" if is_other_index => {}
            "search" if filter.has_time(time) => self.add_search(time, line),
            "search" | "view" => {}
            // An event counts for its search, even if it happened after the period.
            "click" | "conversion" => self.add_event(line),
            _ => return false,
        }
        true
    }

    fn add_search(&mut self, time: Timestamp, line: Line) {
        let (start, end) = self.period.unwrap_or((time, time));
        self.period = Some((start.min(time), end.max(time)));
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

    fn add_event(&mut self, line: Line) {
        let is_click = line.event == "click";
        let ids = line.query_id.into_iter().chain(line.query_ids);
        let ids = ids.map(|id| self.share(id)).collect();
        let positions = line.positions.into_iter().map(Some);
        let objects = line.object_ids.into_iter().filter(|_| is_click);
        let clicks = objects
            .zip(positions.chain(std::iter::repeat(None)))
            .map(|(object, position)| Click {
                object: self.share(object),
                position,
            })
            .collect();
        self.events.push(Event {
            ids,
            is_conversion: !is_click,
            clicks,
        });
    }

    fn share(&mut self, text: String) -> Rc<str> {
        if let Some(known) = self.texts.get(text.as_str()) {
            return Rc::clone(known);
        }
        let text: Rc<str> = text.into();
        self.texts.insert(Rc::clone(&text));
        text
    }

    fn analyze(mut self, offset: UtcOffset) -> Analysis {
        // Exports of Cloud Logging start with the last line, and several logs can overlap.
        self.requests.sort_by_key(|request| request.time);
        self.durations_ms.sort_by(f64::total_cmp);
        let (searches, further_pages) = self.searches();
        let mut queries: HashMap<Rc<str>, QueryCounts> = HashMap::new();
        for search in searches.iter().filter(|search| !search.query.is_empty()) {
            let query = queries.entry(Rc::clone(&search.query)).or_default();
            query.add(search, &searches, offset);
        }
        Analysis {
            log: self,
            queries,
            searches_without_text: searches
                .iter()
                .filter(|search| search.query.is_empty())
                .count(),
            further_pages,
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
            let new = searches.len();
            let mut continued = None;
            if let Some((last, search)) =
                last.and_then(|last| Some((last, searches.get_mut(last)?)))
            {
                let pause = request.time.ms_since(search.last_time);
                let is_same = search.query == request.query;
                if (is_same && pause <= MAX_REFINEMENT_PAUSE_MS)
                    || (request.is_first_page && pause <= MAX_TYPING_PAUSE_MS)
                {
                    continued = Some((last, search));
                } else if request.is_first_page && pause <= MAX_REFINEMENT_PAUSE_MS {
                    search.next = Some(new);
                }
            }
            if !request.is_first_page {
                further_pages = further_pages.saturating_add(1);
                if continued.is_none() {
                    // The first page is not in the log or cannot be told, so this is no new search.
                    continue;
                }
            }
            let position = if let Some((position, search)) = continued {
                search.last_time = request.time;
                if request.is_first_page {
                    search.query = Rc::clone(&request.query);
                    search.typed = Rc::clone(&request.typed);
                    search.found_nothing = request.found_nothing;
                }
                search.has_id |= request.query_id.is_some();
                position
            } else {
                searches.push(Search {
                    start: request.time,
                    last_time: request.time,
                    query: Rc::clone(&request.query),
                    typed: Rc::clone(&request.typed),
                    found_nothing: request.found_nothing,
                    has_id: request.query_id.is_some(),
                    clicks: Vec::new(),
                    is_converted: false,
                    next: None,
                });
                new
            };
            if let Some(user) = user {
                last_of_user.insert(user, position);
            }
            if let Some(id) = &request.query_id {
                search_of_id.insert(id, position);
            }
        }
        for event in &self.events {
            for id in &event.ids {
                let search = search_of_id.get(&**id);
                if let Some(search) = search.and_then(|position| searches.get_mut(*position)) {
                    search.clicks.extend_from_slice(&event.clicks);
                    search.is_converted |= event.is_conversion;
                }
            }
        }
        (searches, further_pages)
    }
}

/// Numbers of searches from which rates can be calculated.
#[derive(Debug, Clone, Copy, Default)]
struct Counts {
    searches: u64,
    without_results: u64,
    with_id: u64,
    clicked: u64,
    converted: u64,
    positions: u64,
    sum_of_positions: f64,
}

impl Counts {
    fn add(&mut self, other: Self) {
        self.searches = self.searches.saturating_add(other.searches);
        self.without_results = self.without_results.saturating_add(other.without_results);
        self.with_id = self.with_id.saturating_add(other.with_id);
        self.clicked = self.clicked.saturating_add(other.clicked);
        self.converted = self.converted.saturating_add(other.converted);
        self.positions = self.positions.saturating_add(other.positions);
        self.sum_of_positions += other.sum_of_positions;
    }

    fn of(search: &Search) -> Self {
        let positions = search.clicks.iter().filter_map(|click| click.position);
        Self {
            searches: 1,
            without_results: search.found_nothing.into(),
            with_id: search.has_id.into(),
            clicked: (!search.clicks.is_empty()).into(),
            converted: search.is_converted.into(),
            positions: to_u64(positions.clone().count()),
            sum_of_positions: positions.sum(),
        }
    }

    fn numbers(self) -> Numbers {
        Numbers {
            searches: self.searches,
            without_results: self.without_results,
            no_results_rate: rate(self.without_results, self.searches),
            with_id: self.with_id,
            clicked: self.clicked,
            click_through_rate: rate(self.clicked, self.with_id),
            average_click_position: average(self.sum_of_positions, self.positions),
            converted: self.converted,
            conversion_rate: rate(self.converted, self.with_id),
        }
    }
}

/// The searches for one query.
#[derive(Debug, Default)]
struct QueryCounts {
    by_day: BTreeMap<String, Counts>,
    spellings: HashMap<Rc<str>, u64>,
    /// Clicks and the sum of their positions for each object.
    objects: HashMap<Rc<str>, Counts>,
    /// Queries of the next searches of users who did not click anything.
    next: HashMap<Rc<str>, u64>,
}

impl QueryCounts {
    fn add(&mut self, search: &Search, searches: &[Search], offset: UtcOffset) {
        let day = self.by_day.entry(offset.day(search.start)).or_default();
        day.add(Counts::of(search));
        count(&mut self.spellings, Rc::clone(&search.typed));
        for Click { object, position } in &search.clicks {
            let object = self.objects.entry(Rc::clone(object)).or_default();
            object.add(Counts {
                clicked: 1,
                positions: position.is_some().into(),
                sum_of_positions: position.unwrap_or(0.0),
                ..Counts::default()
            });
        }
        let next = search.next.and_then(|next| searches.get(next));
        let next = next.filter(|next| !next.query.is_empty() && next.query != search.query);
        if let Some(next) = next.filter(|_| search.clicks.is_empty()) {
            count(&mut self.next, Rc::clone(&next.query));
        }
    }

    fn total(&self) -> Counts {
        let mut total = Counts::default();
        self.by_day.values().for_each(|day| total.add(*day));
        total
    }
}

/// Searches of all queries, and what else the log has.
#[derive(Debug)]
struct Analysis {
    log: Log,
    queries: HashMap<Rc<str>, QueryCounts>,
    searches_without_text: usize,
    further_pages: u64,
}

impl Analysis {
    fn report(&self, top: usize) -> Report {
        let mut total = Counts::default();
        let mut by_day: BTreeMap<String, Counts> = BTreeMap::new();
        for query in self.queries.values() {
            for (day, counts) in &query.by_day {
                total.add(*counts);
                by_day.entry(day.clone()).or_default().add(*counts);
            }
        }
        let requests = &self.log.requests;
        let users: HashSet<_> = requests.iter().filter_map(|it| it.user.as_ref()).collect();
        let without_user = requests.iter().filter(|it| it.user.is_none()).count();
        // Without any click, probably nothing reports them, so that says nothing about the queries.
        let share_of_clicks = ratio(total.clicked, total.with_id);
        Report {
            from: self.log.period.map(|(start, _)| start),
            to: self.log.period.map(|(_, end)| end),
            requests: to_u64(requests.len()),
            requests_by_index: self.log.indexes.clone(),
            requests_without_user_token: to_u64(without_user),
            failed_requests: self.log.errors.values().sum(),
            user_tokens: to_u64(users.len()),
            numbers: total.numbers(),
            searches_without_text: to_u64(self.searches_without_text),
            further_pages: self.further_pages,
            duration_ms: Percentiles::of(&self.log.durations_ms),
            by_day: days(&by_day),
            top_queries: self.list(top, |counts| counts.searches),
            queries_without_results: self.list(top, |counts| counts.without_results),
            queries_with_few_clicks: self.list(top, |counts| {
                if ratio(counts.clicked, counts.with_id) < share_of_clicks / 2.0 {
                    let unclicked = counts.with_id.saturating_sub(counts.clicked);
                    unclicked.saturating_sub(counts.without_results)
                } else {
                    0
                }
            }),
            errors: ranked(&self.log.errors, top)
                .map(|(error, requests)| ErrorReport {
                    error: error.clone(),
                    requests,
                })
                .collect(),
            skipped_lines: self.log.skipped_lines,
        }
    }

    /// Returns the queries with the largest `rank`, without those where it is 0.
    fn list(&self, top: usize, rank: impl Fn(Counts) -> u64) -> Vec<QueryReport> {
        let ranks: HashMap<_, _> = self
            .queries
            .iter()
            .map(|(query, counts)| (query, rank(counts.total())))
            .filter(|(_, rank)| *rank > 0)
            .collect();
        let report = |(query, _): (&&Rc<str>, u64)| {
            let counts = self.queries.get(*query)?;
            let next = ranked(&counts.next, 1).next();
            Some(QueryReport {
                query: self.spelling(query),
                numbers: counts.total().numbers(),
                next_query: next.map(|(next, _)| self.spelling(next)),
            })
        };
        ranked(&ranks, top).filter_map(report).collect()
    }

    /// Returns the most frequent spelling of `query`.
    fn spelling(&self, query: &Rc<str>) -> String {
        let counts = self.queries.get(query);
        let spelling = counts.and_then(|counts| ranked(&counts.spellings, 1).next());
        spelling.map_or(query, |(typed, _)| typed).to_string()
    }

    fn details(&self, query: &str, top: usize) -> Details {
        let normalized = normalize_text(query);
        let normalized = normalized.trim();
        // The log has the text without the marks of the query syntax, so the typed text helps, too.
        let found = self.queries.get_key_value(normalized).or_else(|| {
            let mut queries = self.queries.iter();
            queries.find(|(_, counts)| counts.spellings.contains_key(query.trim()))
        });
        let empty = QueryCounts::default();
        let counts = found.map_or(&empty, |(_, counts)| counts);
        let clicks = counts.objects.iter().map(|(id, it)| (id, it.clicked));
        let clicks: HashMap<_, _> = clicks.collect();
        let object = |(id, clicks): (&&Rc<str>, u64)| {
            let counts = counts.objects.get(*id)?;
            Some(ObjectReport {
                object_id: id.to_string(),
                clicks,
                average_position: average(counts.sum_of_positions, counts.positions),
            })
        };
        Details {
            query: found.map_or_else(|| query.to_owned(), |(query, _)| self.spelling(query)),
            spellings: ranked(&counts.spellings, top)
                .map(|(typed, searches)| QueryCount {
                    query: typed.to_string(),
                    searches,
                })
                .collect(),
            numbers: counts.total().numbers(),
            by_day: days(&counts.by_day),
            clicked_objects: ranked(&clicks, top).filter_map(object).collect(),
            next_queries: ranked(&counts.next, top)
                .map(|(next, searches)| QueryCount {
                    query: self.spelling(next),
                    searches,
                })
                .collect(),
        }
    }
}

/// Numbers of some searches. Rates are between 0 and 1, or `null` if there is nothing to count.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Numbers {
    /// Searches with a text. All requests with which a user typed it are one search.
    searches: u64,
    without_results: u64,
    no_results_rate: Option<f64>,
    /// Searches whose clicks can be known.
    with_id: u64,
    clicked: u64,
    click_through_rate: Option<f64>,
    average_click_position: Option<f64>,
    converted: u64,
    conversion_rate: Option<f64>,
}

/// What the logs tell about the searches.
#[derive(Debug, Serialize)]
struct Report {
    from: Option<Timestamp>,
    to: Option<Timestamp>,
    requests: u64,
    requests_by_index: BTreeMap<String, u64>,
    requests_without_user_token: u64,
    failed_requests: u64,
    user_tokens: u64,
    #[serde(flatten)]
    numbers: Numbers,
    searches_without_text: u64,
    further_pages: u64,
    duration_ms: Option<Percentiles>,
    by_day: Vec<DayReport>,
    top_queries: Vec<QueryReport>,
    queries_without_results: Vec<QueryReport>,
    queries_with_few_clicks: Vec<QueryReport>,
    errors: Vec<ErrorReport>,
    skipped_lines: u64,
}

/// What the logs tell about one query.
#[derive(Debug, Serialize)]
struct Details {
    /// The most frequent spelling.
    query: String,
    spellings: Vec<QueryCount>,
    #[serde(flatten)]
    numbers: Numbers,
    by_day: Vec<DayReport>,
    clicked_objects: Vec<ObjectReport>,
    /// What the same users searched for next if they did not click anything.
    next_queries: Vec<QueryCount>,
}

#[derive(Debug, Serialize)]
struct DayReport {
    day: String,
    #[serde(flatten)]
    numbers: Numbers,
}

#[derive(Debug, Serialize)]
struct QueryReport {
    /// The most frequent spelling.
    query: String,
    #[serde(flatten)]
    numbers: Numbers,
    /// The most frequent of the next searches of users who did not click anything.
    next_query: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
struct QueryCount {
    query: String,
    searches: u64,
}

#[derive(Debug, PartialEq, Serialize)]
struct ObjectReport {
    object_id: String,
    clicks: u64,
    average_position: Option<f64>,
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
    ///
    /// They are in whole microseconds, because clocks of browsers give values such as `2.400000035762787`.
    fn of(sorted: &[f64]) -> Option<Self> {
        let percentile = |percent: usize| {
            let rank = sorted.len().saturating_mul(percent).div_ceil(100);
            let value = sorted.get(rank.saturating_sub(1))?;
            Some((value * 1000.0).round() / 1000.0)
        };
        Some(Self {
            p50: percentile(50)?,
            p95: percentile(95)?,
            p99: percentile(99)?,
        })
    }
}

fn days(by_day: &BTreeMap<String, Counts>) -> Vec<DayReport> {
    let report = |(day, counts): (&String, &Counts)| DayReport {
        day: day.clone(),
        numbers: counts.numbers(),
    };
    by_day.iter().map(report).collect()
}

/// Returns up to `top` keys with the largest counts, and the same order each time.
fn ranked<K: Ord>(counts: &HashMap<K, u64>, top: usize) -> impl Iterator<Item = (&K, u64)> {
    let mut ranked: Vec<_> = counts.iter().map(|(key, count)| (key, *count)).collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked.into_iter().take(top)
}

fn count<K: Eq + std::hash::Hash>(counts: &mut HashMap<K, u64>, key: K) {
    let count = counts.entry(key).or_default();
    *count = count.saturating_add(1);
}

fn to_u64(count: usize) -> u64 {
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// Returns `part` of `whole`, or 0 if there is nothing.
fn ratio(part: u64, whole: u64) -> f64 {
    u64_to_f64(part) / u64_to_f64(whole.max(1))
}

fn rate(part: u64, whole: u64) -> Option<f64> {
    (whole > 0).then(|| rounded(ratio(part, whole)))
}

fn average(sum: f64, count: u64) -> Option<f64> {
    (count > 0).then(|| rounded(sum / u64_to_f64(count)))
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

impl Numbers {
    /// Prints the numbers below each other.
    fn print(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(out, "Searches         {}", self.searches)?;
        writeln!(
            out,
            "  no results     {} ({})",
            self.without_results,
            percent(self.no_results_rate)
        )?;
        if self.with_id == 0 {
            return writeln!(out, "  clicked        unknown, because no search has an ID");
        }
        let of = if self.with_id == self.searches {
            String::new()
        } else {
            format!(" of {} with an ID", self.with_id)
        };
        let position = self.average_click_position.map_or_else(String::new, |it| {
            format!(", at position {it:.1} on average")
        });
        writeln!(
            out,
            "  clicked        {}{of} ({}){position}",
            self.clicked,
            percent(self.click_through_rate)
        )?;
        writeln!(
            out,
            "  converted      {}{of} ({})",
            self.converted,
            percent(self.conversion_rate)
        )
    }

    /// Returns the numbers as columns below [`COLUMNS`].
    fn columns(&self) -> String {
        let position = self.average_click_position;
        format!(
            "{:>8}  {:>10}  {:>7}  {:>8}  {:>9}",
            self.searches,
            percent(self.no_results_rate),
            percent(self.click_through_rate),
            position.map_or_else(|| "-".to_owned(), |position| format!("{position:.1}")),
            percent(self.conversion_rate)
        )
    }
}

const COLUMNS: &str = "searches  no results  clicked  position  converted";

impl Report {
    fn print(&self, out: &mut impl Write, offset: UtcOffset) -> io::Result<()> {
        let (Some(from), Some(to)) = (self.from, self.to) else {
            return writeln!(
                out,
                "There are no searches in the log for this period and index ({} lines were skipped).",
                self.skipped_lines
            );
        };
        let (from, to) = (offset.minute(from), offset.minute(to));
        writeln!(out, "Period           {from} to {to} ({offset})")?;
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
        writeln!(out, "User tokens      {}", self.user_tokens)?;
        self.numbers.print(out)?;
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
        self.print_notes(out)?;
        print_days(out, &self.by_day)?;
        for (title, queries) in [
            ("Most frequent queries", &self.top_queries),
            (
                "Queries without results: add a synonym, or what is missing",
                &self.queries_without_results,
            ),
            (
                "Queries with few clicks: look at the first hits",
                &self.queries_with_few_clicks,
            ),
        ] {
            print_queries(out, title, queries)?;
        }
        if !self.errors.is_empty() {
            writeln!(out, "\nErrors\n  requests  error")?;
            for ErrorReport { error, requests } in &self.errors {
                writeln!(out, "  {requests:>8}  {}", printable(error))?;
            }
        }
        if !self.top_queries.is_empty() {
            // Never a query of the log: anybody can search for something that a shell would run, and every
            // shell has other rules for quotes.
            writeln!(out, "\nMore about one query: silt report --query TEXT ...")?;
        }
        Ok(())
    }

    /// Tells which numbers are wrong because something is not set up, and how to change that.
    fn print_notes(&self, out: &mut impl Write) -> io::Result<()> {
        const GUIDE: &str =
            "https://github.com/shiroemons/sqlite-silt/blob/main/docs/search-log.md";
        let mut notes = Vec::new();
        if self.requests_without_user_token > 0 {
            notes.push(format!(
                "{} of {} requests have no user token. Each of them counts as a search, even while \
                 someone types, so there are too many searches. Send the header `X-User-Token`.",
                self.requests_without_user_token, self.requests
            ));
        }
        if self.numbers.searches > 0 && self.numbers.clicked == 0 {
            notes.push(
                "There are no clicks in the log. Set `insights` in InstantSearch, or send them to \
                 `POST /1/events`."
                    .to_owned(),
            );
        }
        for note in &notes {
            writeln!(out, "\nNote: {note}")?;
        }
        if !notes.is_empty() {
            writeln!(out, "See {GUIDE}")?;
        }
        Ok(())
    }
}

impl Details {
    fn print(&self, out: &mut impl Write) -> io::Result<()> {
        writeln!(out, "Query            {}", printable(&self.query))?;
        if self.numbers.searches == 0 {
            return writeln!(out, "Nobody searched for this.");
        }
        let spellings = self.spellings.iter().skip(1);
        let spellings: Vec<_> = spellings.map(|it| printable(&it.query)).collect();
        if !spellings.is_empty() {
            writeln!(out, "Also typed as    {}", spellings.join(", "))?;
        }
        self.numbers.print(out)?;
        print_days(out, &self.by_day)?;
        if !self.clicked_objects.is_empty() {
            writeln!(out, "\nClicked hits\n  clicks  position  object ID")?;
        }
        for object in &self.clicked_objects {
            let position = object.average_position;
            writeln!(
                out,
                "  {:>6}  {:>8}  {}",
                object.clicks,
                position.map_or_else(|| "-".to_owned(), |position| format!("{position:.1}")),
                printable(&object.object_id)
            )?;
        }
        if !self.next_queries.is_empty() {
            writeln!(out, "\nSearched next, without a click\n  searches  query")?;
        }
        for QueryCount { query, searches } in &self.next_queries {
            writeln!(out, "  {searches:>8}  {}", printable(query))?;
        }
        Ok(())
    }
}

fn print_days(out: &mut impl Write, days: &[DayReport]) -> io::Result<()> {
    if days.len() < 2 {
        return Ok(());
    }
    let hidden = days.len().saturating_sub(MAX_PRINTED_DAYS);
    let title = if hidden > 0 {
        format!("Last {MAX_PRINTED_DAYS} days with searches")
    } else {
        "By day".to_owned()
    };
    writeln!(out, "\n{title}\n  day         {COLUMNS}")?;
    for DayReport { day, numbers } in days.iter().skip(hidden) {
        writeln!(out, "  {day}  {}", numbers.columns())?;
    }
    Ok(())
}

fn print_queries(out: &mut impl Write, title: &str, queries: &[QueryReport]) -> io::Result<()> {
    if queries.is_empty() {
        return Ok(());
    }
    // The queries come last, because characters of Japanese take two columns in a terminal.
    let has_next = queries.iter().any(|query| query.next_query.is_some());
    let next = if has_next { " -> searched next" } else { "" };
    writeln!(out, "\n{title}\n  {COLUMNS}  query{next}")?;
    for query in queries {
        let next = query.next_query.as_ref();
        let next = next.map_or_else(String::new, |next| format!(" -> {}", printable(next)));
        let columns = query.numbers.columns();
        writeln!(out, "  {columns}  {}{next}", printable(&query.query))?;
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
            "query": query, "query_normalized": normalize_text(query),
            "total_hits": hits, "offset": 0, "duration_ms": 1.0, "user_token": user, "query_id": id,
        });
        line(seconds, "search", "shop", &fields)
    }

    fn analysis_of(lines: &[Value], filter: &Filter, offset: UtcOffset) -> Analysis {
        let text: Vec<String> = lines.iter().map(Value::to_string).collect();
        let mut log = Log::default();
        log.read(text.join("\n").as_bytes(), filter).unwrap();
        log.analyze(offset)
    }

    fn report_of(lines: &[Value]) -> Report {
        analysis_of(lines, &Filter::default(), UtcOffset::default()).report(10)
    }

    fn click(seconds: u64, id: &str, object: &str, position: u64) -> Value {
        let fields = json!({ "query_id": id, "object_ids": [object], "positions": [position] });
        line(seconds, "click", "shop", &fields)
    }

    fn text_of(report: &Report) -> String {
        let mut text = Vec::new();
        report.print(&mut text, UtcOffset::default()).unwrap();
        String::from_utf8(text).unwrap()
    }

    fn queries(list: &[QueryReport]) -> Vec<(&str, u64)> {
        list.iter()
            .map(|query| (query.query.as_str(), query.numbers.searches))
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
        let report = report_of(&lines);
        assert_eq!((report.requests, report.user_tokens), (8, 2));
        assert_eq!(
            (report.numbers.searches, report.searches_without_text),
            (3, 1)
        );
        assert_eq!(report.numbers.without_results, 0);
        assert_eq!(queries(&report.top_queries), [("マグ", 2), ("陶器", 1)]);
    }

    #[test]
    fn requests_without_a_user_are_not_put_together() {
        let lines = [
            search(0, None, "マ", 5, None),
            search(1, None, "マグ", 0, None),
        ];
        let report = report_of(&lines);
        assert_eq!((report.numbers.searches, report.user_tokens), (2, 0));
        assert_eq!(report.numbers.no_results_rate, Some(0.5));
        assert_eq!(queries(&report.queries_without_results), [("マグ", 1)]);
        let text = text_of(&report);
        assert!(
            text.contains("2 of 2 requests have no user token"),
            "{text}"
        );
        assert!(text.contains("There are no clicks in the log"), "{text}");
    }

    #[test]
    fn days_start_at_midnight_of_the_offset() {
        // 23:59:59 and 0:00 in Japan, and a click for the first search on the next day.
        let midnight = 15 * 3_600;
        let lines = [
            search(midnight - 1, Some("a"), "皿", 3, Some("late")),
            search(midnight, Some("b"), "皿", 0, Some("early")),
            click(midnight + 60, "late", "100", 2),
        ];
        let japan: UtcOffset = "+09:00".parse().unwrap();
        let days = |filter: &Filter, offset| -> Vec<(String, u64, u64)> {
            let report = analysis_of(&lines, filter, offset).report(10);
            let days = report.by_day.into_iter();
            days.map(|it| (it.day, it.numbers.searches, it.numbers.clicked))
                .collect()
        };
        let all = Filter::default();
        assert_eq!(
            days(&all, UtcOffset::default()),
            [("2026-12-25".to_owned(), 2, 1)]
        );
        let first = ("2026-12-25".to_owned(), 1, 1);
        let second = ("2026-12-26".to_owned(), 1, 0);
        assert_eq!(days(&all, japan), [first.clone(), second.clone()]);

        // The day ends before the click, which still counts for its search.
        let now = Timestamp(START);
        let day = |text: &str, is_end| {
            let bound: Bound = text.parse().unwrap();
            Some(bound.resolve(is_end, japan, now))
        };
        let until = Filter {
            until: day("2026-12-25", true),
            ..Filter::default()
        };
        assert_eq!(days(&until, japan), [first]);
        let since = Filter {
            since: day("2026-12-26", false),
            ..Filter::default()
        };
        assert_eq!(days(&since, japan), [second]);
    }

    #[test]
    fn bounds_are_days_times_or_durations() {
        let now = Timestamp(START);
        let resolve = |text: &str, is_end| {
            let bound = text.parse::<Bound>()?;
            Ok(bound.resolve(is_end, UtcOffset::default(), now).to_string())
        };
        for (text, start, end) in [
            (
                "2026-12-18",
                "2026-12-18T00:00:00.000Z",
                "2026-12-19T00:00:00.000Z",
            ),
            (
                "2026-12-18T10:00:00+09:00",
                "2026-12-18T01:00:00.000Z",
                "2026-12-18T01:00:00.000Z",
            ),
            ("7d", "2026-12-18T00:00:00.000Z", "2026-12-18T00:00:00.000Z"),
            (
                "24h",
                "2026-12-24T00:00:00.000Z",
                "2026-12-24T00:00:00.000Z",
            ),
        ] {
            assert_eq!(resolve(text, false), Ok(start.to_owned()), "{text}");
            assert_eq!(resolve(text, true), Ok(end.to_owned()), "{text}");
        }
        for wrong in ["", "d", "-1d", "7", "2026-12-32", "99999999999999d"] {
            let result: Result<String, &str> = resolve(wrong, false);
            assert!(result.is_err(), "{wrong}");
        }
    }

    #[test]
    fn details_show_what_users_clicked_or_searched_for_next() {
        let lines = [
            // One user tries another word, and one comes back much later.
            search(0, Some("a"), "コップ", 0, Some("a1")),
            search(20, Some("a"), "マグ", 5, Some("a2")),
            click(25, "a2", "100", 1),
            search(0, Some("b"), "コップ", 0, Some("b1")),
            search(7_200, Some("b"), "皿", 5, Some("b2")),
            // A click tells that this was no failed attempt.
            search(0, Some("c"), "ﾏｸﾞ", 5, Some("c1")),
            click(5, "c1", "100", 3),
            click(6, "c1", "200", 5),
            search(60, Some("c"), "皿", 5, Some("c2")),
        ];
        let analysis = analysis_of(&lines, &Filter::default(), UtcOffset::default());
        let cup = analysis.details("コップ", 10);
        assert_eq!((cup.numbers.searches, cup.numbers.without_results), (2, 2));
        let next = QueryCount {
            query: "マグ".to_owned(),
            searches: 1,
        };
        assert_eq!(cup.next_queries, [next]);
        let report = analysis.report(10);
        let next: Vec<_> = report.queries_without_results.iter().collect();
        assert_eq!(next[0].next_query.as_deref(), Some("マグ"));

        // Any spelling finds the query.
        let mug = analysis.details(" マグ ", 10);
        assert_eq!((mug.numbers.searches, mug.spellings.len()), (2, 2));
        assert_eq!(mug.next_queries, []);
        let object = |id: &str, clicks, average_position| ObjectReport {
            object_id: id.to_owned(),
            clicks,
            average_position,
        };
        assert_eq!(
            mug.clicked_objects,
            [object("100", 2, Some(2.0)), object("200", 1, Some(5.0))]
        );

        let mut text = Vec::new();
        analysis.details("鍋", 10).print(&mut text).unwrap();
        let text = String::from_utf8(text).unwrap();
        assert!(text.contains("Nobody searched for this"), "{text}");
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
            click(305, "first", "100", 1),
            click(405, "page-2", "200", 24),
            click(405, "missing", "100", 1),
            event(406, "view", json!({ "query_id": "plate" })),
            // A filter is no hit.
            event(
                407,
                "click",
                json!({ "query_id": "plate", "filters": "brand:a" }),
            ),
            event(
                500,
                "conversion",
                json!({ "query_id": "missing", "query_ids": ["missing", "page-2"] }),
            ),
        ];
        let report = report_of(&lines);
        assert_eq!((report.numbers.searches, report.further_pages), (3, 2));
        assert_eq!((report.numbers.with_id, report.numbers.clicked), (3, 1));
        assert_eq!(report.numbers.click_through_rate, Some(0.3333));
        assert_eq!(report.numbers.average_click_position, Some(12.5));
        assert_eq!(
            (report.numbers.converted, report.numbers.conversion_rate),
            (1, Some(0.3333))
        );
        assert_eq!(queries(&report.queries_with_few_clicks), [("皿", 1)]);
        let top: Vec<_> = report
            .top_queries
            .iter()
            .map(|query| query.numbers.click_through_rate)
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
        let filter = Filter {
            index: Some("shop".to_owned()),
            ..Filter::default()
        };
        let report = analysis_of(&lines, &filter, UtcOffset::default()).report(10);
        assert_eq!((report.requests, report.numbers.searches), (1, 1));
        assert_eq!((report.failed_requests, report.skipped_lines), (1, 3));
        assert_eq!(report.duration_ms, Percentiles::of(&[1.0]));
        assert_eq!(report.to, Some(Timestamp(START + 1_000)));
        let text = text_of(&report);
        assert!(text.contains("limit 500 exceeds\u{fffd}[2J"), "{text}");

        assert_eq!(report_of(&lines).requests_by_index.len(), 2);
        let empty = report_of(&[]);
        assert_eq!(
            (empty.numbers.no_results_rate, empty.duration_ms),
            (None, None)
        );
        assert!(text_of(&empty).starts_with("There are no searches"));
    }

    #[test]
    fn the_suggested_command_has_no_text_of_the_log() {
        // PowerShell takes the typographic quote for a plain one, and `cmd.exe` knows only double quotes.
        for query in ["\u{2019}; calc; \u{2019}", "a & calc", "$(calc)"] {
            let text = text_of(&report_of(&[search(0, None, query, 0, None)]));
            let command = text.lines().find(|line| line.contains("--query"));
            assert_eq!(
                command,
                Some("More about one query: silt report --query TEXT ...")
            );
        }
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

        let rounded = Percentiles::of(&[2.400_000_035_762_787]).map(|it| it.p50);
        assert_eq!(rounded, Some(2.4));
    }
}
