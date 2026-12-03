pub mod actions;

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};

use anyhow::{Context, Result};
use chrono::Utc;
use serde::Serialize;
use tokio::time::{sleep, Duration};

use super::{authenticated_client, resolve_org};
use crate::api::{AppSignalClient, LogLine, LogView};
use crate::config::Config;
use crate::error::CliError;
use crate::output::{self, Output};

#[derive(Serialize)]
struct LogLinesResponse<'a> {
    lines: &'a [LogLine],
}

#[derive(Serialize)]
struct LogViewsResponse<'a> {
    views: &'a [LogView],
}

#[derive(Serialize)]
struct LogSourcesResponse<'a> {
    sources: &'a [crate::api::LogSource],
}

/// Tail (stream) log lines for an application, polling every second.
/// Supports filtering by query, severities, source IDs, and log view.
#[allow(clippy::too_many_arguments)]
pub async fn tail(
    app_id: Option<&str>,
    app_name: Option<&str>,
    environment: Option<&str>,
    org: Option<&str>,
    query: Option<&str>,
    severities: Option<&str>,
    source_ids: Option<&str>,
    view: Option<&str>,
    format: Output,
) -> Result<()> {
    let mut config = Config::load()?;
    let org_slug = resolve_org(org, &config)?;
    let client = authenticated_client(&mut config).await?;

    let resolved_app_id = client
        .resolve_app_id(&org_slug, app_id, app_name, environment)
        .await?;

    let (view_query, view_source_ids) = if let Some(view_name) = view {
        let lv = resolve_log_view(&client, &resolved_app_id, view_name).await?;
        (lv.query, lv.source_ids)
    } else {
        (None, None)
    };

    let effective_query = query.map(|q| q.to_string()).or(view_query);
    let effective_source_ids = source_ids
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_string())
                .collect::<Vec<_>>()
        })
        .or(view_source_ids);
    let effective_severities = severities.map(|s| {
        s.split(',')
            .map(|x| x.trim().to_uppercase())
            .collect::<Vec<_>>()
    });

    let (resolved_source_ids, source_names) =
        resolve_search_sources(&client, &resolved_app_id, effective_source_ids.as_deref()).await?;
    let effective_query =
        merge_rest_log_query(effective_query.as_deref(), effective_severities.as_deref());

    crate::status!(
        "Tailing logs{} (Ctrl+C to stop)...",
        if let Some(v) = view {
            format!(" [view: {}]", v)
        } else {
            String::new()
        }
    );

    // Start 60 seconds in the past for initial context
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut start = Utc::now() - chrono::Duration::seconds(60);

    loop {
        let end = Utc::now();
        let start_str = start.to_rfc3339();
        let end_str = end.to_rfc3339();

        let lines = AppSignalClient::rest_log_lines_to_log_lines(
            client
                .list_log_lines_rest(
                    &resolved_app_id,
                    Some(&start_str),
                    Some(&end_str),
                    &resolved_source_ids,
                    &effective_query,
                    100,
                    "ASC",
                    None,
                )
                .await?,
            &source_names,
        );

        for line in &lines {
            if seen_ids.insert(line.id.clone()) {
                print_log_line(line, format)?;
            }
        }

        start = end - chrono::Duration::seconds(120);

        if seen_ids.len() > 1000 {
            seen_ids.clear();
            for line in &lines {
                seen_ids.insert(line.id.clone());
            }
        }

        sleep(Duration::from_secs(1)).await;
    }
}

/// Search log lines (one-shot query). Designed for both human use and LLM consumption.
/// With --page-all, automatically paginates by slicing the time window to collect all results.
#[allow(clippy::too_many_arguments)]
pub async fn search(
    app_id: Option<&str>,
    app_name: Option<&str>,
    environment: Option<&str>,
    org: Option<&str>,
    query: Option<&str>,
    severities: Option<&str>,
    source_ids: Option<&str>,
    view: Option<&str>,
    start: Option<&str>,
    end: Option<&str>,
    limit: Option<i64>,
    order: Option<&str>,
    page_all: bool,
    format: Output,
) -> Result<()> {
    let mut config = Config::load()?;
    let org_slug = resolve_org(org, &config)?;
    let client = authenticated_client(&mut config).await?;

    let resolved_app_id = client
        .resolve_app_id(&org_slug, app_id, app_name, environment)
        .await?;

    let (view_query, view_source_ids) = if let Some(view_name) = view {
        let lv = resolve_log_view(&client, &resolved_app_id, view_name).await?;
        (lv.query, lv.source_ids)
    } else {
        (None, None)
    };

    let effective_query = query.map(|q| q.to_string()).or(view_query);
    let effective_source_ids = source_ids
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_string())
                .collect::<Vec<_>>()
        })
        .or(view_source_ids);
    let effective_severities = severities.map(|s| {
        s.split(',')
            .map(|x| x.trim().to_uppercase())
            .collect::<Vec<_>>()
    });

    let (resolved_source_ids, source_names) =
        resolve_search_sources(&client, &resolved_app_id, effective_source_ids.as_deref()).await?;
    let effective_query =
        merge_rest_log_query(effective_query.as_deref(), effective_severities.as_deref());

    let lines = if page_all {
        fetch_all_pages(
            &client,
            &resolved_app_id,
            start,
            end,
            &resolved_source_ids,
            &effective_query,
            &source_names,
        )
        .await?
    } else {
        let raw_lines = client
            .list_log_lines_rest(
                &resolved_app_id,
                start,
                end,
                &resolved_source_ids,
                &effective_query,
                limit.unwrap_or(100),
                order.unwrap_or("DESC"),
                None,
            )
            .await?;
        AppSignalClient::rest_log_lines_to_log_lines(raw_lines, &source_names)
    };

    output::print_with(LogLinesResponse { lines: &lines }, format, |w| {
        if lines.is_empty() {
            return writeln!(w, "No log lines found.");
        }

        for line in &lines {
            render_log_line_human(w, line)?;
        }

        writeln!(w, "{} log line(s) returned.", lines.len())
    })
}

/// Fetch all log lines in a time range by paginating with time-window slicing.
/// Fetches in ASC order, and when a page returns 100 results (the API cap),
/// uses the last timestamp as the start of the next page.
/// Deduplicates by log line ID to handle boundary overlap.
async fn fetch_all_pages(
    client: &AppSignalClient,
    app_id: &str,
    start: Option<&str>,
    end: Option<&str>,
    source_ids: &[String],
    query: &str,
    source_names: &HashMap<String, String>,
) -> Result<Vec<LogLine>> {
    let mut all_lines: Vec<LogLine> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut current_cursor: Option<String> = None;
    let page_limit: i64 = 100;
    let mut page = 0;

    loop {
        page += 1;
        let batch = AppSignalClient::rest_log_lines_to_log_lines(
            client
                .list_log_lines_rest(
                    app_id,
                    start,
                    end,
                    source_ids,
                    query,
                    page_limit,
                    "ASC",
                    current_cursor.as_deref(),
                )
                .await?,
            source_names,
        );

        let batch_len = batch.len();
        let next_cursor = batch.last().map(|l| l.timestamp.clone());
        let mut new_lines = 0;

        for line in batch {
            if seen_ids.insert(line.id.clone()) {
                all_lines.push(line);
                new_lines += 1;
            }
        }

        crate::status!(
            "Page {}: fetched {} lines ({} total unique)",
            page,
            batch_len,
            all_lines.len()
        );

        // If we got fewer than the limit, we've exhausted the range
        if batch_len < page_limit as usize {
            break;
        }

        // Use the last line's timestamp as the new start boundary
        let next_cursor = next_cursor.context("Unexpected empty result after pagination")?;

        // The cursor is a timestamp, so it cannot move past a full page of
        // lines that share one timestamp. Requesting again would return the
        // same page forever.
        if new_lines == 0 || current_cursor.as_deref() == Some(next_cursor.as_str()) {
            crate::status!(
                "Warning: stopped paging at {}: more than {} log lines share this timestamp, \
                 so the results may be incomplete. Narrow the time range or query to see them all.",
                next_cursor,
                page_limit
            );
            break;
        }

        current_cursor = Some(next_cursor);
    }

    Ok(all_lines)
}

async fn resolve_search_sources(
    client: &AppSignalClient,
    app_id: &str,
    requested_source_ids: Option<&[String]>,
) -> Result<(Vec<String>, HashMap<String, String>)> {
    let sources = client.list_log_sources(app_id).await?;
    let source_names: HashMap<String, String> = sources
        .iter()
        .map(|source| (source.id.clone(), source.name.clone()))
        .collect();

    let resolved_source_ids = match requested_source_ids {
        Some(source_ids) => source_ids.to_vec(),
        None => sources.into_iter().map(|source| source.id).collect(),
    };

    Ok((resolved_source_ids, source_names))
}

pub(crate) fn merge_rest_log_query(query: Option<&str>, severities: Option<&[String]>) -> String {
    let mut parts = Vec::new();

    if let Some(query) = query.filter(|query| !query.trim().is_empty()) {
        parts.push(query.trim().to_string());
    }

    if let Some(severities) = severities.filter(|severities| !severities.is_empty()) {
        let joined = severities
            .iter()
            .map(|severity| severity.to_lowercase())
            .collect::<Vec<_>>()
            .join(",");
        parts.push(format!("severity=[{}]", joined));
    }

    parts.join(" ")
}

/// List all log views (saved filter presets) for an app.
pub async fn views(
    app_id: Option<&str>,
    app_name: Option<&str>,
    environment: Option<&str>,
    org: Option<&str>,
    format: Output,
) -> Result<()> {
    let mut config = Config::load()?;
    let org_slug = resolve_org(org, &config)?;
    let client = authenticated_client(&mut config).await?;

    let resolved_app_id = client
        .resolve_app_id(&org_slug, app_id, app_name, environment)
        .await?;

    let views = client.list_log_views(&resolved_app_id).await?;

    output::print_with(LogViewsResponse { views: &views }, format, |w| {
        render_log_views(w, &views)
    })
}

/// List all log sources for an app.
pub async fn sources(
    app_id: Option<&str>,
    app_name: Option<&str>,
    environment: Option<&str>,
    org: Option<&str>,
    format: Output,
) -> Result<()> {
    let mut config = Config::load()?;
    let org_slug = resolve_org(org, &config)?;
    let client = authenticated_client(&mut config).await?;

    let resolved_app_id = client
        .resolve_app_id(&org_slug, app_id, app_name, environment)
        .await?;

    let sources = client.list_log_sources(&resolved_app_id).await?;

    output::print_with(LogSourcesResponse { sources: &sources }, format, |w| {
        render_log_sources(w, &sources)
    })
}

// -- Helpers --

/// Resolve a log view by name or ID. Tries ID first, then case-insensitive name match.
async fn resolve_log_view(
    client: &AppSignalClient,
    app_id: &str,
    name_or_id: &str,
) -> Result<LogView> {
    // Try by ID first
    if let Ok(view) = client.get_log_view(app_id, name_or_id).await {
        return Ok(view);
    }

    // Fall back to name match
    let views = client.list_log_views(app_id).await?;
    let name_lower = name_or_id.to_lowercase();
    let matches: Vec<&LogView> = views
        .iter()
        .filter(|v| v.name.to_lowercase() == name_lower)
        .collect();

    match matches.len() {
        0 => anyhow::bail!(CliError::msg(format!(
            "No log view found matching '{}'. Use `logs views` to list available views.",
            name_or_id
        ))),
        1 => Ok(matches[0].clone()),
        _ => {
            let descriptions: Vec<String> = matches
                .iter()
                .map(|v| format!("  {} ({})", v.id, v.name))
                .collect();
            anyhow::bail!(CliError::msg(format!(
                "Multiple log views match '{}'. Use the view ID to disambiguate:\n{}",
                name_or_id,
                descriptions.join("\n")
            )))
        }
    }
}

fn print_log_line(line: &LogLine, format: Output) -> Result<()> {
    let stdout = io::stdout();
    let mut w = stdout.lock();
    match format {
        Output::Human => render_log_line_human(&mut w, line)?,
        Output::Json => output::json_line(&mut w, line)?,
    }
    Ok(())
}

fn render_log_line_human(w: &mut dyn Write, line: &LogLine) -> io::Result<()> {
    let source_name = line
        .source
        .as_ref()
        .and_then(|s| s.name.as_deref())
        .unwrap_or("-");

    let metadata: Vec<String> = line
        .json
        .iter()
        .flat_map(|json| {
            json.iter().map(|(key, value)| {
                let value = value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string());
                format!("{key}={value}")
            })
        })
        .collect();
    let metadata = if metadata.is_empty() {
        String::new()
    } else {
        format!(" [{}]", metadata.join(" "))
    };

    writeln!(
        w,
        "{} {:<8} {:<16} {:<24} {}{}",
        line.timestamp,
        line.severity.to_uppercase(),
        source_name,
        line.hostname,
        line.message,
        metadata,
    )
}

fn render_log_views(w: &mut dyn Write, views: &[LogView]) -> io::Result<()> {
    if views.is_empty() {
        return writeln!(w, "No log views found.");
    }

    writeln!(w, "{:<28} {:<40} QUERY", "ID", "NAME")?;
    writeln!(w, "{}", "-".repeat(100))?;

    for v in views {
        let query_str = v.query.as_deref().unwrap_or("-");
        writeln!(
            w,
            "{:<28} {:<40} {}",
            output::truncate(&v.id, 26),
            output::truncate(&v.name, 38),
            output::truncate(query_str, 30),
        )?;
    }

    writeln!(w, "{} log view(s) found.", views.len())
}

fn render_log_sources(w: &mut dyn Write, sources: &[crate::api::LogSource]) -> io::Result<()> {
    if sources.is_empty() {
        return writeln!(w, "No log sources found.");
    }

    writeln!(w, "{:<28} {:<30} {:<12} FORMAT", "ID", "NAME", "TYPE")?;
    writeln!(w, "{}", "-".repeat(80))?;

    for s in sources {
        writeln!(
            w,
            "{:<28} {:<30} {:<12} {}",
            output::truncate(&s.id, 26),
            output::truncate(&s.name, 28),
            s.kind.as_deref().unwrap_or("-"),
            s.fmt.as_deref().unwrap_or("-"),
        )?;
    }

    writeln!(w, "{} log source(s) found.", sources.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{AppSignalClient, LogSourceRef};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    #[test]
    fn test_print_log_line_basic() {
        // Just ensure it doesn't panic
        let line = LogLine {
            id: "abc".to_string(),
            timestamp: "2025-01-01T00:00:00Z".to_string(),
            severity: "error".to_string(),
            hostname: "web-1".to_string(),
            group: None,
            message: "Something went wrong".to_string(),
            json: Some(serde_json::Map::from_iter([(
                "request_id".to_string(),
                json!("123"),
            )])),
            source: Some(LogSourceRef {
                id: "s1".to_string(),
                name: Some("Application".to_string()),
            }),
        };
        print_log_line(&line, Output::Human).unwrap();
    }

    #[test]
    fn test_print_log_line_no_source() {
        let line = LogLine {
            id: "def".to_string(),
            timestamp: "2025-06-15T12:30:00Z".to_string(),
            severity: "info".to_string(),
            hostname: "worker-3".to_string(),
            group: Some("background".to_string()),
            message: "Job completed".to_string(),
            json: None,
            source: None,
        };
        print_log_line(&line, Output::Human).unwrap();
    }

    #[test]
    fn test_print_log_line_empty_json() {
        let line = LogLine {
            id: "ghi".to_string(),
            timestamp: "2025-06-15T12:30:00Z".to_string(),
            severity: "warn".to_string(),
            hostname: "api-1".to_string(),
            group: None,
            message: "Rate limited".to_string(),
            json: Some(serde_json::Map::new()),
            source: Some(LogSourceRef {
                id: "s2".to_string(),
                name: None,
            }),
        };
        print_log_line(&line, Output::Human).unwrap();
    }

    #[test]
    fn test_render_log_line_human_includes_structured_json() {
        let line = LogLine {
            id: "json-log".to_string(),
            timestamp: "2025-06-15T12:30:00Z".to_string(),
            severity: "info".to_string(),
            hostname: "api-1".to_string(),
            group: None,
            message: "Request completed".to_string(),
            json: Some(serde_json::Map::from_iter([
                ("nestjs.context".to_string(), json!("UsersController")),
                ("user".to_string(), json!({ "id": 42 })),
            ])),
            source: None,
        };
        let mut output = Vec::new();

        render_log_line_human(&mut output, &line).unwrap();

        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("nestjs.context=UsersController"));
        assert!(output.contains(r#"user={"id":42}"#));
    }

    fn graphql_log_sources_response(sources: Vec<serde_json::Value>) -> serde_json::Value {
        json!({
            "data": {
                "app": {
                    "logs": {
                        "sources": sources
                    }
                }
            }
        })
    }

    fn log_source_json(id: &str, name: &str) -> serde_json::Value {
        json!({
            "id": id,
            "name": name,
            "type": "custom",
            "fmt": "json"
        })
    }

    fn rest_log_line_json(
        id: &str,
        timestamp: &str,
        severity: &str,
        message: &str,
    ) -> serde_json::Value {
        json!({
            "id": id,
            "timestamp": timestamp,
            "severity": severity,
            "hostname": "web-1",
            "group": null,
            "message": message,
            "json": {},
            "source_id": "src-1"
        })
    }

    #[test]
    fn test_merge_rest_log_query_adds_severities() {
        let query = merge_rest_log_query(
            Some("message:timeout"),
            Some(&["ERROR".to_string(), "WARN".to_string()]),
        );
        assert_eq!(query, "message:timeout severity=[error,warn]");
    }

    #[test]
    fn test_merge_rest_log_query_handles_missing_query() {
        let query = merge_rest_log_query(None, Some(&["ERROR".to_string()]));
        assert_eq!(query, "severity=[error]");
    }

    // -- fetch_all_pages tests --

    #[tokio::test]
    async fn test_fetch_all_pages_single_page() {
        // When results < 100, should return in one page
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(graphql_log_sources_response(vec![
                    log_source_json("src-1", "Application"),
                ])),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v2/logs/lines"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![
                rest_log_line_json("l1", "2025-06-01T12:00:00Z", "INFO", "msg1"),
                rest_log_line_json("l2", "2025-06-01T12:01:00Z", "ERROR", "msg2"),
            ]))
            .mount(&server)
            .await;

        let client = AppSignalClient::with_endpoint("tok", &format!("{}/graphql", server.uri()));
        let (source_ids, source_names) =
            resolve_search_sources(&client, "app1", None).await.unwrap();
        let lines = fetch_all_pages(
            &client,
            "app1",
            Some("2025-06-01T00:00:00Z"),
            Some("2025-06-02T00:00:00Z"),
            &source_ids,
            "",
            &source_names,
        )
        .await
        .unwrap();

        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].id, "l1");
        assert_eq!(lines[1].id, "l2");
    }

    #[tokio::test]
    async fn test_fetch_all_pages_empty() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(graphql_log_sources_response(vec![
                    log_source_json("src-1", "Application"),
                ])),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v2/logs/lines"))
            .respond_with(ResponseTemplate::new(200).set_body_json(Vec::<serde_json::Value>::new()))
            .mount(&server)
            .await;

        let client = AppSignalClient::with_endpoint("tok", &format!("{}/graphql", server.uri()));
        let (source_ids, source_names) =
            resolve_search_sources(&client, "app1", None).await.unwrap();
        let lines = fetch_all_pages(&client, "app1", None, None, &source_ids, "", &source_names)
            .await
            .unwrap();

        assert!(lines.is_empty());
    }

    #[tokio::test]
    async fn test_fetch_all_pages_multi_page() {
        // Simulate pagination: first call returns 100 lines, second returns 30
        let call_count = std::sync::Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(graphql_log_sources_response(vec![
                    log_source_json("src-1", "Application"),
                ])),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v2/logs/lines"))
            .respond_with(move |_req: &Request| {
                let count = call_count_clone.fetch_add(1, Ordering::SeqCst);
                if count == 0 {
                    // First page: exactly 100 lines (triggers pagination)
                    let lines: Vec<serde_json::Value> = (0..100)
                        .map(|i| {
                            rest_log_line_json(
                                &format!("page1-{}", i),
                                &format!("2025-06-01T12:{:02}:00Z", i % 60),
                                "INFO",
                                &format!("message {}", i),
                            )
                        })
                        .collect();
                    ResponseTemplate::new(200).set_body_json(lines)
                } else {
                    // Second page: fewer than 100 (terminates pagination)
                    let lines: Vec<serde_json::Value> = (0..30)
                        .map(|i| {
                            rest_log_line_json(
                                &format!("page2-{}", i),
                                &format!("2025-06-01T13:{:02}:00Z", i % 60),
                                "ERROR",
                                &format!("page2 message {}", i),
                            )
                        })
                        .collect();
                    ResponseTemplate::new(200).set_body_json(lines)
                }
            })
            .mount(&server)
            .await;

        let client = AppSignalClient::with_endpoint("tok", &format!("{}/graphql", server.uri()));
        let (source_ids, source_names) =
            resolve_search_sources(&client, "app1", None).await.unwrap();
        let lines = fetch_all_pages(
            &client,
            "app1",
            Some("2025-06-01T00:00:00Z"),
            Some("2025-06-02T00:00:00Z"),
            &source_ids,
            "",
            &source_names,
        )
        .await
        .unwrap();

        assert_eq!(call_count.load(Ordering::SeqCst), 2);
        assert_eq!(lines.len(), 130); // 100 + 30
        assert_eq!(lines[0].id, "page1-0");
        assert_eq!(lines[99].id, "page1-99");
        assert_eq!(lines[100].id, "page2-0");
    }

    #[tokio::test]
    async fn test_fetch_all_pages_deduplicates() {
        // Second page includes some IDs from first page (boundary overlap)
        let call_count = std::sync::Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(graphql_log_sources_response(vec![
                    log_source_json("src-1", "Application"),
                ])),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v2/logs/lines"))
            .respond_with(move |_req: &Request| {
                let count = call_count_clone.fetch_add(1, Ordering::SeqCst);
                if count == 0 {
                    // First page: exactly 100 lines
                    let lines: Vec<serde_json::Value> = (0..100)
                        .map(|i| {
                            rest_log_line_json(
                                &format!("line-{}", i),
                                &format!("2025-06-01T12:{:02}:00Z", i % 60),
                                "INFO",
                                &format!("msg {}", i),
                            )
                        })
                        .collect();
                    ResponseTemplate::new(200).set_body_json(lines)
                } else {
                    // Second page: 5 duplicates from page 1 + 15 new lines = 20 total
                    let mut lines: Vec<serde_json::Value> = (95..100)
                        .map(|i| {
                            rest_log_line_json(
                                &format!("line-{}", i), // duplicate IDs
                                &format!("2025-06-01T12:{:02}:00Z", i % 60),
                                "INFO",
                                &format!("msg {}", i),
                            )
                        })
                        .collect();
                    for i in 0..15 {
                        lines.push(rest_log_line_json(
                            &format!("new-{}", i),
                            &format!("2025-06-01T13:{:02}:00Z", i % 60),
                            "WARN",
                            &format!("new msg {}", i),
                        ));
                    }
                    ResponseTemplate::new(200).set_body_json(lines)
                }
            })
            .mount(&server)
            .await;

        let client = AppSignalClient::with_endpoint("tok", &format!("{}/graphql", server.uri()));
        let (source_ids, source_names) =
            resolve_search_sources(&client, "app1", None).await.unwrap();
        let lines = fetch_all_pages(&client, "app1", None, None, &source_ids, "", &source_names)
            .await
            .unwrap();

        // 100 from page 1 + 15 new from page 2 (5 dupes removed)
        assert_eq!(lines.len(), 115);
        // Verify no duplicate IDs
        let ids: HashSet<String> = lines.iter().map(|l| l.id.clone()).collect();
        assert_eq!(ids.len(), 115);
    }

    async fn mount_log_sources(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/graphql"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(graphql_log_sources_response(vec![
                    log_source_json("src-1", "Application"),
                ])),
            )
            .mount(server)
            .await;
    }

    async fn fetch_all_pages_with_deadline(server: &MockServer) -> Vec<LogLine> {
        let client = AppSignalClient::with_endpoint("tok", &format!("{}/graphql", server.uri()));
        let (source_ids, source_names) =
            resolve_search_sources(&client, "app1", None).await.unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            fetch_all_pages(&client, "app1", None, None, &source_ids, "", &source_names),
        )
        .await
        .expect("pagination did not terminate")
        .unwrap()
    }

    #[tokio::test]
    async fn test_fetch_all_pages_stops_when_full_page_repeats() {
        // The server keeps returning the same full page: all lines share one
        // timestamp, so the cursor can never move past them.
        let call_count = std::sync::Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let server = MockServer::start().await;
        mount_log_sources(&server).await;
        Mock::given(method("POST"))
            .and(path("/api/v2/logs/lines"))
            .respond_with(move |_req: &Request| {
                call_count_clone.fetch_add(1, Ordering::SeqCst);
                let lines: Vec<serde_json::Value> = (0..100)
                    .map(|i| {
                        rest_log_line_json(
                            &format!("same-{}", i),
                            "2025-06-01T12:00:00Z",
                            "INFO",
                            "msg",
                        )
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(lines)
            })
            .mount(&server)
            .await;

        let lines = fetch_all_pages_with_deadline(&server).await;

        assert_eq!(lines.len(), 100);
        assert_eq!(call_count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn test_fetch_all_pages_stops_when_cursor_does_not_advance() {
        // Every page has new IDs but the same last timestamp, so the next
        // request would use the same cursor again.
        let call_count = std::sync::Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();
        let server = MockServer::start().await;
        mount_log_sources(&server).await;
        Mock::given(method("POST"))
            .and(path("/api/v2/logs/lines"))
            .respond_with(move |_req: &Request| {
                let call = call_count_clone.fetch_add(1, Ordering::SeqCst);
                let lines: Vec<serde_json::Value> = (0..100)
                    .map(|i| {
                        rest_log_line_json(
                            &format!("call{}-{}", call, i),
                            "2025-06-01T12:00:00Z",
                            "INFO",
                            "msg",
                        )
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(lines)
            })
            .mount(&server)
            .await;

        let lines = fetch_all_pages_with_deadline(&server).await;

        assert_eq!(call_count.load(Ordering::SeqCst), 2);
        assert_eq!(lines.len(), 200);
    }
}
