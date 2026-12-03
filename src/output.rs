//! Output rendering for CLI commands.
//!
//! Convention (enforced by `clippy.toml` at the repo root):
//!
//! - Command *results* go through [`print`]. Never `println!`.
//! - Status messages (progress, prompts, "OK") use the [`crate::status`] macro
//!   so they always land on stderr and don't pollute `--output json`.
//! - The global `--output` flag picks the format; commands don't decide.

#![allow(clippy::disallowed_macros)]

use std::io::{self, Write};

use anyhow::{Error, Result};
use clap::ValueEnum;
use serde::{Serialize, Serializer};
use tabled::{Table, Tabled};

use crate::error::CliError;

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum Output {
    #[default]
    Human,
    Json,
}

/// Anything a command produces as its result.
///
/// JSON falls out of `Serialize` for free; only the human view is hand-rolled.
pub trait Render: Serialize {
    fn render_human(&self, w: &mut dyn Write) -> io::Result<()>;
}

struct CustomRender<T, F> {
    value: T,
    render_human: F,
}

impl<T: Serialize, F> Serialize for CustomRender<T, F> {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.value.serialize(serializer)
    }
}

impl<T: Serialize, F> Render for CustomRender<T, F>
where
    F: Fn(&mut dyn Write) -> io::Result<()>,
{
    fn render_human(&self, w: &mut dyn Write) -> io::Result<()> {
        (self.render_human)(w)
    }
}

/// The single entry point for printing command results.
pub fn print<T: Render>(value: &T, format: Output) -> Result<()> {
    let stdout = io::stdout();
    let mut w = stdout.lock();
    write(value, format, &mut w)
}

fn write<T: Render>(value: &T, format: Output, w: &mut dyn Write) -> Result<()> {
    let mut sanitized = SanitizingWriter::new(w);
    write_unsanitized(value, format, &mut sanitized)?;
    sanitized.flush()?;
    Ok(())
}

/// Write without escaping terminal control characters. Only for output that
/// contains no server-supplied data and needs its own escape sequences.
fn write_unsanitized<T: Render>(value: &T, format: Output, mut w: &mut dyn Write) -> Result<()> {
    match format {
        Output::Human => value.render_human(&mut w)?,
        Output::Json => {
            serde_json::to_writer_pretty(&mut w, value)?;
            writeln!(w)?;
        }
    }
    Ok(())
}

/// Render a command result to an injected writer, using the standard output format.
pub fn write_with<T, F>(value: T, format: Output, w: &mut dyn Write, render_human: F) -> Result<()>
where
    T: Serialize,
    F: Fn(&mut dyn Write) -> io::Result<()>,
{
    write(
        &CustomRender {
            value,
            render_human,
        },
        format,
        w,
    )
}

/// Print a command result without a bespoke named `Render` type.
pub fn print_with<T, F>(value: T, format: Output, render_human: F) -> Result<()>
where
    T: Serialize,
    F: Fn(&mut dyn Write) -> io::Result<()>,
{
    print(
        &CustomRender {
            value,
            render_human,
        },
        format,
    )
}

/// Like [`print_with`], but lets the human renderer emit terminal escape
/// sequences (for example colors). Only use this when the human output
/// contains no data from the AppSignal API.
pub fn print_trusted_with<T, F>(value: T, format: Output, render_human: F) -> Result<()>
where
    T: Serialize,
    F: Fn(&mut dyn Write) -> io::Result<()>,
{
    let stdout = io::stdout();
    let mut w = stdout.lock();
    write_unsanitized(
        &CustomRender {
            value,
            render_human,
        },
        format,
        &mut w,
    )
}

/// A writer that makes text safe to show in a terminal.
///
/// Data from the AppSignal API (log lines, incident messages, app names, error
/// details) can contain terminal control sequences. Printed as-is, these can
/// rewrite the screen, hide text, change the window title, or on some
/// terminals trigger other behavior. This writer replaces control characters
/// with visible escapes like `\x1b`, except for newlines and tabs. It also
/// escapes Unicode bidirectional overrides, which can make text display in a
/// different order than it is stored.
pub struct SanitizingWriter<W: Write> {
    inner: W,
    /// Bytes of a UTF-8 character that was split across writes.
    pending: Vec<u8>,
}

impl<W: Write> SanitizingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            pending: Vec::new(),
        }
    }

    fn write_sanitized_str(&mut self, text: &str) -> io::Result<()> {
        let mut clean_start = 0;
        for (index, ch) in text.char_indices() {
            if let Some(escaped) = escape_terminal_char(ch) {
                self.inner.write_all(&text.as_bytes()[clean_start..index])?;
                self.inner.write_all(escaped.as_bytes())?;
                clean_start = index + ch.len_utf8();
            }
        }
        self.inner.write_all(&text.as_bytes()[clean_start..])
    }
}

fn escape_terminal_char(ch: char) -> Option<String> {
    match ch {
        '\n' | '\t' => None,
        '\u{0}'..='\u{1f}' | '\u{7f}' => Some(format!("\\x{:02x}", ch as u32)),
        // C1 control characters, including the 8-bit CSI (U+009B).
        '\u{80}'..='\u{9f}'
        // Bidirectional formatting characters.
        | '\u{202a}'..='\u{202e}'
        | '\u{2066}'..='\u{2069}' => Some(format!("\\u{{{:x}}}", ch as u32)),
        _ => None,
    }
}

impl<W: Write> Write for SanitizingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(buf);

        let mut rest = bytes.as_slice();
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    self.write_sanitized_str(text)?;
                    rest = &[];
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    // `valid_up_to` guarantees this prefix is valid UTF-8.
                    self.write_sanitized_str(std::str::from_utf8(valid).unwrap_or_default())?;
                    match error.error_len() {
                        // Incomplete character at the end: wait for more bytes.
                        None => {
                            self.pending = after.to_vec();
                            rest = &[];
                        }
                        // Invalid bytes: show them escaped rather than raw.
                        Some(len) => {
                            for byte in &after[..len] {
                                write!(self.inner, "\\x{:02x}", byte)?;
                            }
                            rest = &after[len..];
                        }
                    }
                }
            }
        }

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            let pending = std::mem::take(&mut self.pending);
            for byte in pending {
                write!(self.inner, "\\x{:02x}", byte)?;
            }
        }
        self.inner.flush()
    }
}

impl<W: Write> Drop for SanitizingWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// Escape terminal control characters in a string; see [`SanitizingWriter`].
#[cfg(test)]
pub fn sanitize_for_terminal(text: &str) -> String {
    let mut output = Vec::new();
    {
        let mut writer = SanitizingWriter::new(&mut output);
        let _ = writer.write_all(text.as_bytes());
    }
    String::from_utf8(output).unwrap_or_default()
}

/// Render rows as a table. Compose inside a `Render::render_human` impl.
pub fn table<T: Tabled>(w: &mut dyn Write, rows: impl IntoIterator<Item = T>) -> io::Result<()> {
    writeln!(w, "{}", Table::new(rows))
}

pub fn truncate(value: &str, max: usize) -> String {
    let char_count = value.chars().count();
    if char_count <= max {
        value.to_string()
    } else {
        format!(
            "{}...",
            value
                .chars()
                .take(max.saturating_sub(3))
                .collect::<String>()
        )
    }
}

/// Write a single JSON value followed by a newline.
pub fn json_line<T: Serialize>(w: &mut dyn Write, value: &T) -> Result<()> {
    serde_json::to_writer(&mut *w, value)?;
    writeln!(w)?;
    Ok(())
}

#[derive(Serialize)]
struct ErrorResponse<'a> {
    error: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<&'a str>,
}

fn debug_errors_enabled() -> bool {
    std::env::var_os("APPSIGNAL_CLI_DEBUG").is_some()
}

/// Resolve an error to its user-facing message.
///
/// If the outermost error is a [`CliError`] — either constructed directly
/// (`bail!(CliError::...)`) or installed as context (`.context(CliError::...)?`)
/// — its `Display` is shown verbatim. That's the convention: the outermost
/// context is the user-relevant story, deeper causes are technical detail.
///
/// Otherwise the error is internal: hidden behind a generic message, or
/// shown raw when `APPSIGNAL_CLI_DEBUG=1` is set.
fn sanitize_error_message(error: &Error) -> String {
    if let Some(user) = error.downcast_ref::<CliError>() {
        return user.to_string();
    }

    if debug_errors_enabled() {
        error.to_string()
    } else {
        "Something went wrong inside appsignal-cli. Try again, and rerun with `APPSIGNAL_CLI_DEBUG=1` if you need the internal error details.".to_string()
    }
}

fn error_details(error: &Error) -> Option<String> {
    if !debug_errors_enabled() {
        return None;
    }

    let details: Vec<String> = error
        .chain()
        .skip(1)
        .map(|cause| cause.to_string())
        .collect();
    if details.is_empty() {
        None
    } else {
        Some(details.join("\ncaused by: "))
    }
}

/// Print a user-facing command error.
pub fn print_error(error: &Error, format: Output) -> Result<()> {
    let message = sanitize_error_message(error);
    let details = error_details(error);

    match format {
        Output::Human => {
            let stderr = io::stderr();
            let mut w = SanitizingWriter::new(stderr.lock());
            writeln!(w, "Error: {}", message)?;
            if let Some(details) = details {
                writeln!(w, "caused by: {}", details)?;
            }
        }
        Output::Json => {
            let stderr = io::stderr();
            let mut w = stderr.lock();
            serde_json::to_writer_pretty(
                &mut w,
                &ErrorResponse {
                    error: &message,
                    details: details.as_deref(),
                },
            )?;
            writeln!(w)?;
        }
    }

    Ok(())
}

fn render_boxed_lines<T: AsRef<str>>(lines: &[T]) -> String {
    let width = lines
        .iter()
        .map(|line| line.as_ref().len())
        .max()
        .unwrap_or(0);
    let mut output = String::new();

    output.push('+');
    output.push_str(&"-".repeat(width + 2));
    output.push('+');
    output.push('\n');

    for line in lines {
        output.push_str(&format!("| {:<width$} |\n", line.as_ref(), width = width));
    }

    output.push('+');
    output.push_str(&"-".repeat(width + 2));
    output.push('+');

    output
}

/// Print a boxed status message to stderr.
pub fn status_box<T: AsRef<str>>(lines: &[T]) {
    crate::status!("{}", render_boxed_lines(lines));
}

/// Render key/value pairs as a detail panel. For "show one thing" commands.
#[allow(dead_code)] // part of the demonstrated surface; first caller lands in the migration
pub fn detail(w: &mut dyn Write, pairs: &[(&str, &str)]) -> io::Result<()> {
    let width = pairs.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    for (k, v) in pairs {
        writeln!(w, "{:<width$}  {}", format!("{}:", k), v, width = width + 1)?;
    }
    Ok(())
}

/// Print a status message to stderr — progress, prompts, confirmations.
///
/// Terminal control characters are escaped; see [`SanitizingWriter`].
///
/// Routes through one macro so we can later swap in colored output or
/// `indicatif` without touching every callsite.
#[macro_export]
macro_rules! status {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let stderr = std::io::stderr();
        let mut stderr = $crate::output::SanitizingWriter::new(stderr.lock());
        let _ = writeln!(stderr, $($arg)*);
    }};
}

#[cfg(test)]
mod tests {
    use super::{
        print_error, render_boxed_lines, sanitize_error_message, sanitize_for_terminal, truncate,
        write_with, Output, SanitizingWriter,
    };
    use crate::error::CliError;
    use anyhow::{anyhow, Context};
    use std::io::Write;

    #[test]
    fn render_boxed_lines_wraps_content_in_ascii_box() {
        let rendered =
            render_boxed_lines(&["Upgrade required", "Current: 0.2.1", "Latest:  1.0.0"]);

        assert!(rendered.starts_with('+'));
        assert!(rendered.contains("| Upgrade required |"));
        assert!(rendered.contains("Current: 0.2.1"));
        assert!(rendered.contains("Latest:  1.0.0"));
        assert!(rendered.ends_with('+'));
    }

    #[test]
    fn truncate_keeps_short_strings_unchanged() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello", 5), "hello");
        assert_eq!(truncate("", 10), "");
    }

    #[test]
    fn truncate_adds_ellipsis_to_long_strings() {
        assert_eq!(truncate("hello world", 8), "hello...");
        assert_eq!(truncate("hello", 3), "...");
        assert_eq!(truncate("abcdef", 5), "ab...");
    }

    #[test]
    fn truncate_does_not_split_utf8_characters() {
        assert_eq!(truncate("héllo world", 8), "héllo...");
    }

    #[test]
    fn print_error_writes_without_error() {
        let err: anyhow::Error = CliError::msg("Friendly error").into();

        assert!(print_error(&err, Output::Human).is_ok());
        assert!(print_error(&err, Output::Json).is_ok());
    }

    #[test]
    fn sanitize_shows_clierror_verbatim() {
        let err: anyhow::Error = CliError::AuthRejected { detail: None }.into();

        assert_eq!(
            sanitize_error_message(&err),
            "Authentication failed. Your AppSignal credentials were rejected. Run `appsignal-cli auth login` again."
        );
    }

    #[test]
    fn sanitize_finds_clierror_through_chain() {
        // Mirrors the real usage: `Result::context(CliError::msg(...))?` on a
        // failing internal call. The CliError context must surface as the
        // user-facing message, with the inner cause available under DEBUG.
        let inner: Result<(), std::io::Error> = Err(std::io::Error::other("boom"));
        let err = inner
            .context(CliError::msg("Application not found"))
            .unwrap_err();

        assert_eq!(sanitize_error_message(&err), "Application not found");
    }

    #[test]
    fn sanitize_hides_unknown_errors() {
        // SAFETY: tests run in a single-threaded slice for env access here.
        // SAFE: env::remove_var is only unsafe in Rust 2024 multi-threaded contexts; ok in cfg(test).
        std::env::remove_var("APPSIGNAL_CLI_DEBUG");

        let err = anyhow!("database pool poisoned: internal sentinel");

        assert!(sanitize_error_message(&err).contains("Something went wrong inside appsignal-cli"));
    }

    #[test]
    fn sanitize_escapes_ansi_and_osc_sequences() {
        assert_eq!(
            sanitize_for_terminal("\x1b[2J\x1b]0;pwned\x07ok"),
            "\\x1b[2J\\x1b]0;pwned\\x07ok"
        );
    }

    #[test]
    fn sanitize_keeps_newlines_tabs_and_unicode() {
        assert_eq!(
            sanitize_for_terminal("line 1\n\tcafé ☕ 日本"),
            "line 1\n\tcafé ☕ 日本"
        );
    }

    #[test]
    fn sanitize_escapes_carriage_return_backspace_and_del() {
        assert_eq!(
            sanitize_for_terminal("safe\rfake\x08\x7f"),
            "safe\\x0dfake\\x08\\x7f"
        );
    }

    #[test]
    fn sanitize_escapes_c1_controls_and_bidi_overrides() {
        assert_eq!(
            sanitize_for_terminal("a\u{9b}31mb\u{202e}c\u{2066}"),
            "a\\u{9b}31mb\\u{202e}c\\u{2066}"
        );
    }

    #[test]
    fn sanitizing_writer_handles_characters_split_across_writes() {
        let mut output = Vec::new();
        {
            let mut writer = SanitizingWriter::new(&mut output);
            // U+009B (C1 CSI) is 0xC2 0x9B in UTF-8; é is 0xC3 0xA9.
            writer.write_all(&[b'a', 0xC2]).unwrap();
            writer.write_all(&[0x9B, b'b', 0xC3]).unwrap();
            writer.write_all(&[0xA9]).unwrap();
        }
        assert_eq!(String::from_utf8(output).unwrap(), "a\\u{9b}bé");
    }

    #[test]
    fn sanitizing_writer_escapes_invalid_utf8() {
        let mut output = Vec::new();
        {
            let mut writer = SanitizingWriter::new(&mut output);
            writer.write_all(&[b'a', 0xFF, 0x1B, b'b']).unwrap();
        }
        assert_eq!(String::from_utf8(output).unwrap(), "a\\xff\\x1bb");
    }

    #[test]
    fn human_output_escapes_server_supplied_controls() {
        let mut output = Vec::new();
        write_with(
            serde_json::json!({"message": "\x1b[31mred"}),
            Output::Human,
            &mut output,
            |w| {
                let message = "\x1b[31mred";
                writeln!(w, "{message}")
            },
        )
        .unwrap();
        assert_eq!(String::from_utf8(output).unwrap(), "\\x1b[31mred\n");
    }

    #[test]
    fn json_output_escapes_controls_as_json() {
        let mut output = Vec::new();
        write_with(
            serde_json::json!({"message": "\x1b[31mred"}),
            Output::Json,
            &mut output,
            |w| writeln!(w, "unused"),
        )
        .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(!text.contains('\x1b'));
        assert!(text.contains("\\u001b[31mred"));
    }
}
