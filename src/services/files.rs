//! User files: import (download, parse, validate, preview, confirm) and export.
//!
//! Downloads are bounded by the declared, `getFile` and actual sizes, held in memory only.
//! A confirmed import is all-or-nothing in one transaction with one `import` journal row
//! and does not count toward the hourly manual-input limit. Exported CSV cells get a
//! leading `'` against formula injection, which the import removes again.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashSet};
use std::fmt;

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use serde::Serialize;
use serde_json::{Map, Value};
use teloxide::types::FileMeta;
use thiserror::Error;

use crate::dialog::{self, ActiveDialog, Dialog, ImportRow};
use crate::domain::{
    parse_date, parse_year, BirthDate, BirthdaySource, DateError, DayMonth, Limits, NameError,
    Note, PersonName, QuotaError, Username,
};
use crate::error::{AppError, InternalError, UserError};
use crate::i18n::{self, Key, Lang};
use crate::schedule::resume_last_processed;
use crate::services::birthdays::{AutoEnabled, ChatTarget};
use crate::storage::birthdays::{Birthday, NewBirthday};
use crate::storage::change_log::ChangeAction;
use crate::storage::chats::ChatDefaults;
use crate::storage::{
    BirthdayRepository, ChangeLogRepository, ChatRepository, Storage, StorageError, Transaction,
};
use crate::telegram::api::DOWNLOAD_LIMIT_EXCEEDED;
use crate::telegram::callback::ExportFormat;
use crate::telegram::{ApiError, TelegramApi};

/// UTF-8 byte order mark: accepted on import, written on CSV export.
pub const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// File name of a JSON export.
pub const EXPORT_JSON_FILE_NAME: &str = "birthdays.json";

/// File name of a CSV export.
pub const EXPORT_CSV_FILE_NAME: &str = "birthdays.csv";

/// File name of the import template.
pub const TEMPLATE_FILE_NAME: &str = "birthdays_template.csv";

/// Longest user value quoted back in the preview, in characters.
const SHOWN_VALUE_MAX_CHARS: usize = 32;

/// Most unknown field names listed in the preview of a v1 file.
const MAX_IGNORED_FIELDS: usize = 10;

/// Segment starts a spreadsheet may run as a formula; exported with a leading `'`.
const CSV_INJECTION_PREFIXES: [char; 6] = ['=', '+', '-', '@', '\t', '\r'];

/// Characters after which a spreadsheet may start a new cell.
const CSV_SEGMENT_SEPARATORS: [char; 2] = [';', ','];

/// Value of the `format` field of a JSON v2 file.
const JSON_FORMAT_TAG: &str = "birthday_bot";

/// Value of the `version` field of a JSON v2 file.
const JSON_VERSION: u64 = 2;

/// Columns of a CSV export, in order.
const CSV_EXPORT_HEADER: [&str; 5] = ["name", "date", "year", "username", "notes"];

/// Columns of the import template.
const CSV_TEMPLATE_HEADER: [&str; 4] = ["name", "date", "year", "username"];

/// Known fields of a JSON v2 file (top level).
const V2_TOP_FIELDS: [&str; 3] = ["format", "version", "birthdays"];

/// Known fields of a record in JSON v1 and v2.
const RECORD_FIELDS: [&str; 5] = ["name", "date", "year", "username", "notes"];

// --- download -----------------------------------------------------------------

/// Why a document could not be downloaded.
#[derive(Debug, Clone, Copy, Error)]
pub enum FileError {
    /// The file is larger than [`Limits::max_import_file_bytes`].
    #[error("file too large, at most {max_bytes} bytes")]
    TooLarge {
        /// The configured maximum size in bytes.
        max_bytes: u64,
    },
    /// `getFile` or the download failed (no text from Telegram).
    #[error("telegram file request failed")]
    Telegram(#[source] ApiError),
}

impl AppError {
    /// Maps a file error: an oversized file is a user error, the rest is internal.
    pub fn from_file(error: FileError) -> Self {
        match error {
            FileError::TooLarge { max_bytes } => {
                AppError::User(UserError::FileTooLarge { max_bytes })
            }
            FileError::Telegram(source) => {
                AppError::Internal(InternalError::new("files.download", source))
            }
        }
    }
}

/// Checks a size against the import file limit.
fn check_size(limits: &Limits, size: u64) -> Result<(), FileError> {
    limits.check_file_size(size).map_err(|error| match error {
        QuotaError::FileTooLarge { max, .. } => FileError::TooLarge { max_bytes: max },
        // Unreachable, but keeps the function panic-free.
        _ => FileError::TooLarge {
            max_bytes: limits.max_import_file_bytes,
        },
    })
}

/// Downloads a document sent by the user into memory.
///
/// The declared size is checked before any request; a missing one (`u32::MAX`
/// from teloxide) counts as too large. Holds no lock, so callers must not either.
pub async fn download_document(
    api: &dyn TelegramApi,
    file: &FileMeta,
    limits: &Limits,
) -> Result<Vec<u8>, FileError> {
    let max_bytes = limits.max_import_file_bytes;
    check_size(limits, u64::from(file.size))?;
    let info = api
        .get_file_meta(&file.id)
        .await
        .map_err(FileError::Telegram)?;
    check_size(limits, info.size)?;
    api.download(&info.path, max_bytes).await.map_err(|error| {
        if error.code() == DOWNLOAD_LIMIT_EXCEEDED {
            FileError::TooLarge { max_bytes }
        } else {
            FileError::Telegram(error)
        }
    })
}

// --- parsing ------------------------------------------------------------------

/// Kind of an imported file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    /// JSON, v1 or v2 form.
    Json,
    /// CSV.
    Csv,
}

/// Form an imported file was recognised as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceFormat {
    /// JSON without `format`: the v1 form.
    JsonV1,
    /// JSON with `"format":"birthday_bot"`, version 2.
    JsonV2,
    /// CSV with a header row.
    Csv,
}

impl SourceFormat {
    /// Stable code for logs.
    pub const fn code(self) -> &'static str {
        match self {
            Self::JsonV1 => "json_v1",
            Self::JsonV2 => "json_v2",
            Self::Csv => "csv",
        }
    }
}

/// Why a whole file was rejected.
///
/// Paths and column names come from the user's file; `Display` and `Debug` never
/// print them, so they stay out of logs.
#[derive(Clone, PartialEq, Eq, Error)]
pub enum ParseError {
    /// The file is not valid UTF-8.
    #[error("file is not valid UTF-8")]
    NotUtf8,
    /// JSON syntax error at a 1-based line and column.
    #[error("JSON syntax error")]
    JsonSyntax {
        /// Line of the error.
        line: usize,
        /// Column of the error.
        column: usize,
    },
    /// JSON v2 field that the format does not have.
    #[error("unknown JSON field")]
    JsonUnknownField {
        /// JSON path of the field, e.g. `birthdays[2].note`.
        path: String,
    },
    /// A required JSON field is missing.
    #[error("required JSON field is missing")]
    JsonMissingField {
        /// JSON path of the missing field.
        path: String,
    },
    /// A JSON value has the wrong type or an unsupported value.
    #[error("invalid JSON value")]
    JsonInvalidValue {
        /// JSON path of the value (`$` for the whole document).
        path: String,
    },
    /// The CSV header has no `name` or no `date` column.
    #[error("CSV header misses a required column")]
    CsvHeader,
    /// The CSV header has a column the import does not know.
    #[error("unknown CSV column")]
    CsvUnknownColumn {
        /// The column name as written (shortened).
        column: String,
    },
    /// A CSV column appears twice in the header.
    #[error("duplicate CSV column")]
    CsvDuplicateColumn {
        /// The column name (lower case).
        column: String,
    },
    /// The CSV reader failed at a line.
    #[error("CSV syntax error")]
    CsvSyntax {
        /// 1-based line of the error.
        line: u64,
    },
    /// More data rows than [`Limits::max_import_rows`].
    #[error("file has more rows than allowed")]
    TooManyRows {
        /// Configured maximum.
        max: u32,
    },
}

impl ParseError {
    /// Stable code for logs (no user data).
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NotUtf8 => "file_not_utf8",
            Self::JsonSyntax { .. } => "json_syntax",
            Self::JsonUnknownField { .. } => "json_unknown_field",
            Self::JsonMissingField { .. } => "json_missing_field",
            Self::JsonInvalidValue { .. } => "json_invalid_value",
            Self::CsvHeader => "csv_header",
            Self::CsvUnknownColumn { .. } => "csv_unknown_column",
            Self::CsvDuplicateColumn { .. } => "csv_duplicate_column",
            Self::CsvSyntax { .. } => "csv_syntax",
            Self::TooManyRows { .. } => "too_many_rows",
        }
    }
}

impl fmt::Debug for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ParseError({})", self.code())
    }
}

/// Where a row is in the file, for the report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RowPosition {
    /// 1-based line of a CSV file.
    Line(u64),
    /// 1-based number of a record in the JSON `birthdays` array.
    Record(usize),
}

/// Why one row was rejected; `Debug` does not print the shown values.
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum RowProblem {
    /// No name.
    NameEmpty,
    /// The name is longer than 64 graphemes.
    NameTooLong,
    /// The name has a forbidden character, a link or a line break.
    NameChars,
    /// No date.
    DateEmpty,
    /// The date has a bad format or does not exist.
    DateInvalid {
        /// The date as written (shortened).
        shown: String,
    },
    /// The year is out of range, invalid for 29.02 or contradicts the date.
    YearInvalid {
        /// The year or date as written (shortened).
        shown: String,
    },
    /// The username does not match `^[A-Za-z0-9_]{5,32}$`.
    UsernameInvalid,
    /// The note is longer than 100 characters or has control characters.
    NoteInvalid,
    /// A CSV row with another number of cells than the header.
    Columns,
}

impl RowProblem {
    /// Stable code for logs and tests.
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NameEmpty => "name_empty",
            Self::NameTooLong => "name_too_long",
            Self::NameChars => "name_chars",
            Self::DateEmpty => "date_empty",
            Self::DateInvalid { .. } => "date_invalid",
            Self::YearInvalid { .. } => "year_invalid",
            Self::UsernameInvalid => "username_invalid",
            Self::NoteInvalid => "note_invalid",
            Self::Columns => "columns",
        }
    }
}

impl fmt::Debug for RowProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RowProblem({})", self.code())
    }
}

/// A rejected row with its position.
#[derive(Debug, Clone)]
pub struct RowReject {
    /// Where the row is.
    pub position: RowPosition,
    /// What is wrong.
    pub problem: RowProblem,
}

/// A row as read from the file, before validation.
#[derive(Clone, Default)]
struct RawRow {
    position: Option<RowPosition>,
    name: Option<String>,
    date: Option<String>,
    year: Option<String>,
    username: Option<String>,
    notes: Option<String>,
    problem: Option<RowProblem>,
}

/// A parsed file with raw, unvalidated rows; `Debug` prints only counts.
#[derive(Clone)]
pub struct ParsedFile {
    format: SourceFormat,
    rows: Vec<RawRow>,
    ignored_fields: Vec<String>,
}

impl fmt::Debug for ParsedFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedFile")
            .field("format", &self.format)
            .field("rows", &self.rows.len())
            .field("ignored_fields", &self.ignored_fields.len())
            .finish()
    }
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes)
}

/// Picks the file kind by extension, then MIME type, then content.
pub fn detect_kind(
    file_name: Option<&str>,
    mime_type: Option<&str>,
    bytes: &[u8],
) -> Option<FileKind> {
    let extension = file_name
        .and_then(|name| name.rsplit_once('.'))
        .map(|(_, ext)| ext.to_ascii_lowercase());
    match extension.as_deref() {
        Some("json") => return Some(FileKind::Json),
        Some("csv") => return Some(FileKind::Csv),
        _ => {}
    }
    if let Some(mime) = mime_type.map(str::to_ascii_lowercase) {
        if mime.contains("json") {
            return Some(FileKind::Json);
        }
        if mime == "text/csv" || mime.contains("comma-separated") {
            return Some(FileKind::Csv);
        }
    }
    let content = strip_bom(bytes);
    match content.iter().find(|b| !b.is_ascii_whitespace()) {
        Some(b'{') => Some(FileKind::Json),
        Some(_) => {
            let text = std::str::from_utf8(content).ok()?;
            let first = text.lines().next()?.to_lowercase();
            (first.contains("name") && first.contains("date")).then_some(FileKind::Csv)
        }
        None => None,
    }
}

/// Parses `bytes` into raw rows; a file over `max_rows` is rejected as a whole.
///
/// JSON with a `format` field is strict v2; without it, lenient v1 whose unknown
/// fields are only reported.
pub fn parse_file(kind: FileKind, bytes: &[u8], max_rows: u32) -> Result<ParsedFile, ParseError> {
    let text = std::str::from_utf8(strip_bom(bytes)).map_err(|_| ParseError::NotUtf8)?;
    match kind {
        FileKind::Json => parse_json(text, max_rows),
        FileKind::Csv => parse_csv(text, max_rows),
    }
}

/// A user value made safe to show: invisible characters replaced, length capped.
fn shown(text: &str) -> String {
    let text = text.trim();
    let mut out: String = text
        .chars()
        .take(SHOWN_VALUE_MAX_CHARS)
        .map(|c| {
            if c.is_control() || crate::domain::is_always_invisible(c) {
                '?'
            } else {
                c
            }
        })
        .collect();
    if text.chars().nth(SHOWN_VALUE_MAX_CHARS).is_some() {
        out.push('…');
    }
    out
}

fn is_over_row_limit(len: usize, max_rows: u32) -> bool {
    u64::try_from(len).map_or(true, |len| len > u64::from(max_rows))
}

fn parse_json(text: &str, max_rows: u32) -> Result<ParsedFile, ParseError> {
    let value: Value = serde_json::from_str(text).map_err(|error| ParseError::JsonSyntax {
        line: error.line(),
        column: error.column(),
    })?;
    let Value::Object(top) = value else {
        return Err(ParseError::JsonInvalidValue { path: "$".into() });
    };
    match top.get("format") {
        None => parse_json_v1(&top, max_rows),
        Some(Value::String(tag)) if tag == JSON_FORMAT_TAG => parse_json_v2(&top, max_rows),
        Some(_) => Err(ParseError::JsonInvalidValue {
            path: "format".into(),
        }),
    }
}

/// The `birthdays` array of a JSON document.
fn read_birthdays_array(top: &Map<String, Value>, max_rows: u32) -> Result<&[Value], ParseError> {
    match top.get("birthdays") {
        Some(Value::Array(items)) if is_over_row_limit(items.len(), max_rows) => {
            Err(ParseError::TooManyRows { max: max_rows })
        }
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err(ParseError::JsonInvalidValue {
            path: "birthdays".into(),
        }),
        None => Err(ParseError::JsonMissingField {
            path: "birthdays".into(),
        }),
    }
}

fn format_record_path(index: usize, field: &str) -> String {
    format!("birthdays[{index}].{}", shown(field))
}

/// An optional string field: absent and `null` are `None`.
fn read_optional_string(
    record: &Map<String, Value>,
    index: usize,
    field: &str,
) -> Result<Option<String>, ParseError> {
    match record.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(ParseError::JsonInvalidValue {
            path: format_record_path(index, field),
        }),
    }
}

/// The `year` field: absent, `null` or a non-negative integer.
fn read_optional_year(
    record: &Map<String, Value>,
    index: usize,
) -> Result<Option<String>, ParseError> {
    match record.get("year") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .map(|year| Some(year.to_string()))
            .ok_or_else(|| ParseError::JsonInvalidValue {
                path: format_record_path(index, "year"),
            }),
        Some(_) => Err(ParseError::JsonInvalidValue {
            path: format_record_path(index, "year"),
        }),
    }
}

fn read_json_record(index: usize, record: &Map<String, Value>) -> Result<RawRow, ParseError> {
    Ok(RawRow {
        position: Some(RowPosition::Record(index.saturating_add(1))),
        name: read_optional_string(record, index, "name")?,
        date: read_optional_string(record, index, "date")?,
        year: read_optional_year(record, index)?,
        username: read_optional_string(record, index, "username")?,
        notes: read_optional_string(record, index, "notes")?,
        problem: None,
    })
}

fn parse_json_v2(top: &Map<String, Value>, max_rows: u32) -> Result<ParsedFile, ParseError> {
    if let Some(field) = top
        .keys()
        .find(|key| !V2_TOP_FIELDS.contains(&key.as_str()))
    {
        return Err(ParseError::JsonUnknownField { path: shown(field) });
    }
    match top.get("version") {
        None => {
            return Err(ParseError::JsonMissingField {
                path: "version".into(),
            })
        }
        Some(Value::Number(number)) if number.as_u64() == Some(JSON_VERSION) => {}
        Some(_) => {
            return Err(ParseError::JsonInvalidValue {
                path: "version".into(),
            })
        }
    }
    let items = read_birthdays_array(top, max_rows)?;
    let mut rows = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::Object(record) = item else {
            return Err(ParseError::JsonInvalidValue {
                path: format!("birthdays[{index}]"),
            });
        };
        if let Some(field) = record
            .keys()
            .find(|key| !RECORD_FIELDS.contains(&key.as_str()))
        {
            return Err(ParseError::JsonUnknownField {
                path: format_record_path(index, field),
            });
        }
        for required in ["name", "date"] {
            if !record.contains_key(required) {
                return Err(ParseError::JsonMissingField {
                    path: format!("birthdays[{index}].{required}"),
                });
            }
        }
        rows.push(read_json_record(index, record)?);
    }
    Ok(ParsedFile {
        format: SourceFormat::JsonV2,
        rows,
        ignored_fields: Vec::new(),
    })
}

fn parse_json_v1(top: &Map<String, Value>, max_rows: u32) -> Result<ParsedFile, ParseError> {
    let items = read_birthdays_array(top, max_rows)?;
    let mut ignored = BTreeSet::new();
    ignored.extend(
        top.keys()
            .filter(|key| key.as_str() != "birthdays")
            .map(|key| shown(key)),
    );
    let mut rows = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::Object(record) = item else {
            return Err(ParseError::JsonInvalidValue {
                path: format!("birthdays[{index}]"),
            });
        };
        ignored.extend(
            record
                .keys()
                .filter(|key| !RECORD_FIELDS.contains(&key.as_str()))
                .map(|key| shown(key)),
        );
        rows.push(read_json_record(index, record)?);
    }
    Ok(ParsedFile {
        format: SourceFormat::JsonV1,
        rows,
        ignored_fields: ignored.into_iter().take(MAX_IGNORED_FIELDS).collect(),
    })
}

/// Column of a CSV file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CsvColumn {
    Name,
    Date,
    Year,
    Username,
    Notes,
    RawDate,
}

impl CsvColumn {
    fn parse(header: &str) -> Option<Self> {
        match header.trim().to_lowercase().as_str() {
            "name" => Some(Self::Name),
            "date" => Some(Self::Date),
            "year" => Some(Self::Year),
            "username" => Some(Self::Username),
            "notes" => Some(Self::Notes),
            "raw_date" => Some(Self::RawDate),
            _ => None,
        }
    }
}

/// `;` if the header has a semicolon but no comma (decimal-comma locales), else `,`.
fn sniff_delimiter(text: &str) -> u8 {
    let first = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    if !first.contains(',') && first.contains(';') {
        b';'
    } else {
        b','
    }
}

/// Inverse of [`csv_safe`].
fn unescape_csv_cell(cell: &str) -> Cow<'_, str> {
    if !cell.contains('\'') {
        return Cow::Borrowed(cell);
    }
    let mut out = String::with_capacity(cell.len());
    let mut at_start = true;
    let mut chars = cell.chars().peekable();
    while let Some(c) = chars.next() {
        if at_start {
            if c == ' ' {
                out.push(c);
                continue;
            }
            at_start = false;
            if c == '\'' && chars.peek().is_some_and(|&next| is_formula_or_quote(next)) {
                continue;
            }
        }
        out.push(c);
        if CSV_SEGMENT_SEPARATORS.contains(&c) {
            at_start = true;
        }
    }
    Cow::Owned(out)
}

fn csv_error_line(error: &csv::Error) -> u64 {
    error.position().map_or(0, csv::Position::line)
}

fn parse_csv_header(record: &csv::StringRecord) -> Result<Vec<CsvColumn>, ParseError> {
    let mut columns = Vec::with_capacity(record.len());
    for cell in record {
        let cell = cell.trim_start_matches('\u{feff}');
        let column = CsvColumn::parse(cell).ok_or_else(|| ParseError::CsvUnknownColumn {
            column: shown(cell),
        })?;
        if columns.contains(&column) {
            return Err(ParseError::CsvDuplicateColumn {
                column: shown(&cell.to_lowercase()),
            });
        }
        columns.push(column);
    }
    if !columns.contains(&CsvColumn::Name) || !columns.contains(&CsvColumn::Date) {
        return Err(ParseError::CsvHeader);
    }
    Ok(columns)
}

fn parse_csv_row(columns: &[CsvColumn], record: &csv::StringRecord) -> RawRow {
    let line = record.position().map_or(0, csv::Position::line);
    let mut row = RawRow {
        position: Some(RowPosition::Line(line)),
        ..RawRow::default()
    };
    if record.len() != columns.len() {
        row.problem = Some(RowProblem::Columns);
        return row;
    }
    let mut raw_date = None;
    for (column, cell) in columns.iter().zip(record.iter()) {
        let value = Some(unescape_csv_cell(cell).into_owned());
        match column {
            CsvColumn::Name => row.name = value,
            CsvColumn::Date => row.date = value,
            CsvColumn::Year => row.year = value,
            CsvColumn::Username => row.username = value,
            CsvColumn::Notes => row.notes = value,
            CsvColumn::RawDate => raw_date = value,
        }
    }
    if present(row.date.as_ref()).is_none() && present(raw_date.as_ref()).is_some() {
        // Exported `needs_review` record: validate the raw date so the report names it.
        row.date = raw_date;
    }
    row
}

fn parse_csv(text: &str, max_rows: u32) -> Result<ParsedFile, ParseError> {
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(sniff_delimiter(text))
        .has_headers(false)
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(text.as_bytes());
    let mut columns: Option<Vec<CsvColumn>> = None;
    let mut rows = Vec::new();
    for result in reader.records() {
        let record = result.map_err(|error| ParseError::CsvSyntax {
            line: csv_error_line(&error),
        })?;
        if record.iter().all(str::is_empty) {
            continue;
        }
        match &columns {
            None => columns = Some(parse_csv_header(&record)?),
            Some(columns) => {
                if is_over_row_limit(rows.len().saturating_add(1), max_rows) {
                    return Err(ParseError::TooManyRows { max: max_rows });
                }
                rows.push(parse_csv_row(columns, &record));
            }
        }
    }
    if columns.is_none() {
        return Err(ParseError::CsvHeader);
    }
    Ok(ParsedFile {
        format: SourceFormat::Csv,
        rows,
        ignored_fields: Vec::new(),
    })
}

// --- validation ---------------------------------------------------------------

/// Result of [`validate`].
#[derive(Clone)]
pub struct Validated {
    /// Valid rows in file order.
    pub rows: Vec<ImportRow>,
    /// Rejected rows in file order.
    pub rejected: Vec<RowReject>,
}

impl fmt::Debug for Validated {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Validated")
            .field("rows", &self.rows.len())
            .field("rejected", &self.rejected.len())
            .finish()
    }
}

/// Validates every row with the rules of manual input.
pub fn validate(parsed: &ParsedFile, current_year: i32) -> Validated {
    let mut rows = Vec::with_capacity(parsed.rows.len());
    let mut rejected = Vec::new();
    for (index, raw) in parsed.rows.iter().enumerate() {
        match validate_row(raw, current_year) {
            Ok(row) => rows.push(row),
            Err(problem) => rejected.push(RowReject {
                position: raw
                    .position
                    .unwrap_or(RowPosition::Record(index.saturating_add(1))),
                problem,
            }),
        }
    }
    Validated { rows, rejected }
}

fn present(value: Option<&String>) -> Option<&str> {
    value.map(|v| v.trim()).filter(|v| !v.is_empty())
}

fn to_name_problem(error: NameError) -> RowProblem {
    match error {
        NameError::Empty => RowProblem::NameEmpty,
        NameError::TooLong => RowProblem::NameTooLong,
        NameError::LineBreak
        | NameError::ControlChar
        | NameError::Forbidden(_)
        | NameError::Url
        | NameError::Charset
        | NameError::TooComplex => RowProblem::NameChars,
    }
}

fn to_date_problem(error: DateError, text: &str) -> RowProblem {
    match error {
        DateError::Empty => RowProblem::DateEmpty,
        DateError::YearTooEarly { .. }
        | DateError::YearInFuture { .. }
        | DateError::NotLeapYear { .. } => RowProblem::YearInvalid { shown: shown(text) },
        DateError::NonAsciiDigit
        | DateError::BadFormat
        | DateError::MonthOutOfRange { .. }
        | DateError::DayOutOfRange { .. } => RowProblem::DateInvalid { shown: shown(text) },
    }
}

fn validate_row(raw: &RawRow, current_year: i32) -> Result<ImportRow, RowProblem> {
    if let Some(problem) = &raw.problem {
        return Err(problem.clone());
    }
    let name_text = present(raw.name.as_ref()).ok_or(RowProblem::NameEmpty)?;
    let name = PersonName::parse(name_text).map_err(to_name_problem)?;
    let date_text = present(raw.date.as_ref()).ok_or(RowProblem::DateEmpty)?;
    let mut date =
        parse_date(date_text, current_year).map_err(|e| to_date_problem(e, date_text))?;
    if let Some(year_text) = present(raw.year.as_ref()) {
        let invalid = || RowProblem::YearInvalid {
            shown: shown(year_text),
        };
        let year = parse_year(year_text, date.day_month(), current_year).map_err(|_| invalid())?;
        if date.year().is_some_and(|in_date| in_date != year) {
            return Err(invalid());
        }
        date = BirthDate::new(date.day_month(), Some(u32::from(year)), current_year)
            .map_err(|_| invalid())?;
    }
    let username = present(raw.username.as_ref())
        .map(Username::parse)
        .transpose()
        .map_err(|_| RowProblem::UsernameInvalid)?;
    let note = present(raw.notes.as_ref())
        .map(Note::parse)
        .transpose()
        .map_err(|_| RowProblem::NoteInvalid)?;
    Ok(ImportRow {
        name: name.into_string(),
        day: date.day_month().day(),
        month: date.day_month().month(),
        year: date.year().map(i32::from),
        username: username.map(Username::into_string),
        note: note.map(Note::into_string),
    })
}

/// Builds the record of a confirmed row, re-validating it after the dialog round trip.
fn build_new_birthday(
    row: &ImportRow,
    current_year: i32,
    actor_user_id: Option<i64>,
    now: DateTime<Utc>,
) -> Option<NewBirthday> {
    let name = PersonName::parse(&row.name).ok()?;
    let day_month = DayMonth::new(u32::from(row.day), u32::from(row.month)).ok()?;
    let year = row.year.map(u32::try_from).transpose().ok()?;
    let date = BirthDate::new(day_month, year, current_year).ok()?;
    let username = row
        .username
        .as_deref()
        .map(Username::parse)
        .transpose()
        .ok()?;
    let note = row.note.as_deref().map(Note::parse).transpose().ok()?;
    Some(NewBirthday::from_input(
        name,
        date,
        username,
        note,
        BirthdaySource::File,
        actor_user_id,
        now,
    ))
}

// --- preview and confirmation ---------------------------------------------------

/// What the preview of an import shows; `Debug` prints only counts.
#[derive(Clone)]
pub struct Preview {
    /// The recognised form.
    pub format: SourceFormat,
    /// Rows that will be imported, in file order.
    pub rows: Vec<ImportRow>,
    /// How many of [`Preview::rows`] are probable duplicates.
    pub duplicates: usize,
    /// Rejected rows, in file order.
    pub rejected: Vec<RowReject>,
    /// Ignored unknown fields of a v1 file.
    pub ignored_fields: Vec<String>,
    /// Records in the chat now.
    pub current: u64,
    /// Record quota of the chat.
    pub limit: u32,
}

impl Preview {
    /// Whether the rows fit the chat quota.
    pub fn is_within_quota(&self) -> bool {
        let rows = u64::try_from(self.rows.len()).unwrap_or(u64::MAX);
        self.current.saturating_add(rows) <= u64::from(self.limit)
    }
}

impl fmt::Debug for Preview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Preview")
            .field("format", &self.format)
            .field("rows", &self.rows.len())
            .field("duplicates", &self.duplicates)
            .field("rejected", &self.rejected.len())
            .field("ignored_fields", &self.ignored_fields.len())
            .field("current", &self.current)
            .field("limit", &self.limit)
            .finish()
    }
}

/// Result of [`FileService::confirm`].
#[derive(Debug, Clone)]
pub enum ConfirmOutcome {
    /// Every row was saved.
    Imported {
        /// Number of new records.
        count: usize,
        /// `Some` if the import switched reminders on.
        auto_enabled: Option<AutoEnabled>,
    },
    /// Nothing was saved: the rows no longer fit the quota. The dialog is used up.
    QuotaExceeded {
        /// Records in the chat.
        current: u64,
        /// Rows of the import.
        incoming: u64,
        /// Record quota.
        limit: u32,
    },
}

/// An export or template file built in memory.
#[derive(Clone)]
pub struct ExportFile {
    /// File name for `sendDocument`.
    pub file_name: &'static str,
    /// Content.
    pub bytes: Vec<u8>,
    /// Number of records in the file.
    pub records: usize,
}

impl fmt::Debug for ExportFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportFile")
            .field("file_name", &self.file_name)
            .field("bytes", &self.bytes.len())
            .field("records", &self.records)
            .finish()
    }
}

/// Key of a probable duplicate: name key, day, month.
type DuplicateKey = (String, u8, u8);

/// Service of file import and export. Cheap to clone (the storage handle is shared).
#[derive(Debug, Clone)]
pub struct FileService<S> {
    db: S,
    limits: Limits,
    chat_defaults: ChatDefaults,
}

impl<S: Storage> FileService<S> {
    /// Creates the service; `chat_defaults` apply to lazily created chat rows.
    pub fn new(db: S, limits: Limits, chat_defaults: ChatDefaults) -> Self {
        Self {
            db,
            limits,
            chat_defaults,
        }
    }

    /// The configured quotas.
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Validates `parsed` and builds the preview (read-only).
    pub async fn preview(
        &self,
        chat_id: i64,
        parsed: &ParsedFile,
        now: DateTime<Utc>,
    ) -> Result<Preview, AppError> {
        let mut tx = self.db.begin_read().await.map_err(AppError::from_storage)?;
        let today = self.load_chat_today(&mut tx, chat_id, now).await?;
        let validated = validate(parsed, today.year());
        let existing = load_existing_keys(&mut tx, chat_id, today).await?;
        let current = tx
            .count_birthdays(chat_id)
            .await
            .map_err(AppError::from_storage)?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        let mut seen: HashSet<DuplicateKey> = HashSet::with_capacity(validated.rows.len());
        let mut duplicates = 0usize;
        for row in &validated.rows {
            let key = (
                PersonName::from_stored(row.name.clone()).key(),
                row.day,
                row.month,
            );
            let in_chat = existing.contains(&key);
            let in_file = !seen.insert(key);
            if in_chat || in_file {
                duplicates = duplicates.saturating_add(1);
            }
        }
        let preview = Preview {
            format: parsed.format,
            rows: validated.rows,
            duplicates,
            rejected: validated.rejected,
            ignored_fields: parsed.ignored_fields.clone(),
            current,
            limit: self.limits.max_birthdays_per_chat,
        };
        tracing::debug!(
            event = "file_preview",
            chat_id,
            format = preview.format.code(),
            count = preview.rows.len(),
            rejected = preview.rejected.len(),
            duplicates = preview.duplicates,
            "file import preview built"
        );
        Ok(preview)
    }

    /// Imports the rows held by `dialog` in one write transaction.
    ///
    /// Consumes the dialog, so a repeated press imports nothing
    /// ([`UserError::DialogExpired`]).
    pub async fn confirm(
        &self,
        target: &ChatTarget<'_>,
        actor_user_id: Option<i64>,
        dialog: &ActiveDialog,
        now: DateTime<Utc>,
    ) -> Result<ConfirmOutcome, AppError> {
        let Dialog::ImportConfirm { rows } = &dialog.dialog else {
            return Err(AppError::Internal(InternalError::message(
                "services.files.wrong_dialog",
            )));
        };
        let chat_id = target.chat_id;
        let mut tx = self.db.begin().await.map_err(AppError::from_storage)?;
        tx.ensure_chat(
            chat_id,
            target.kind,
            target.language_code,
            &self.chat_defaults,
            now,
        )
        .await
        .map_err(AppError::from_storage)?;
        dialog::consume(&mut tx, dialog, now)
            .await
            .map_err(AppError::from_dialog)?;
        let current = tx
            .count_birthdays(chat_id)
            .await
            .map_err(AppError::from_storage)?;
        let incoming = u64::try_from(rows.len()).unwrap_or(u64::MAX);
        if let Err(error) = self.limits.check_import(current, incoming) {
            // The import is refused as a whole; only the dialog is used up.
            Transaction::commit(tx)
                .await
                .map_err(AppError::from_storage)?;
            tracing::info!(
                event = "file_import_refused",
                chat_id,
                count = rows.len(),
                error_code = "quota",
                "file import refused by the chat quota"
            );
            return Ok(match error {
                QuotaError::TooManyRows { max, .. } => ConfirmOutcome::QuotaExceeded {
                    current,
                    incoming,
                    limit: max,
                },
                _ => ConfirmOutcome::QuotaExceeded {
                    current,
                    incoming,
                    limit: self.limits.max_birthdays_per_chat,
                },
            });
        }
        let current_year = self.load_chat_today(&mut tx, chat_id, now).await?.year();
        for row in rows {
            let new =
                build_new_birthday(row, current_year, actor_user_id, now).ok_or_else(|| {
                    AppError::Internal(InternalError::message("services.files.bad_row"))
                })?;
            tx.insert_birthday(chat_id, &new, now)
                .await
                .map_err(AppError::from_storage)?;
        }
        tx.record_change(chat_id, actor_user_id, ChangeAction::Import, None, now)
            .await
            .map_err(AppError::from_storage)?;
        let auto_enabled = if rows.is_empty() {
            None
        } else {
            enable_if_unset(&mut tx, chat_id, now).await?
        };
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        tracing::info!(
            event = "file_import_done",
            chat_id,
            count = rows.len(),
            auto_enabled = auto_enabled.is_some(),
            "file import confirmed"
        );
        Ok(ConfirmOutcome::Imported {
            count: rows.len(),
            auto_enabled,
        })
    }

    /// Builds the export file of every record of `chat_id`; `None` if there are none.
    pub async fn export(
        &self,
        chat_id: i64,
        format: ExportFormat,
        now: DateTime<Utc>,
    ) -> Result<Option<ExportFile>, AppError> {
        let mut tx = self.db.begin_read().await.map_err(AppError::from_storage)?;
        let today = self.load_chat_today(&mut tx, chat_id, now).await?;
        let records = load_all_records(&mut tx, chat_id, today).await?;
        Transaction::commit(tx)
            .await
            .map_err(AppError::from_storage)?;
        if records.is_empty() {
            return Ok(None);
        }
        let rows: Vec<ExportRecord> = records.iter().map(ExportRecord::of).collect();
        let file = match format {
            ExportFormat::Json => ExportFile {
                file_name: EXPORT_JSON_FILE_NAME,
                bytes: render_json(&rows)
                    .map_err(|error| AppError::internal("services.files.render_json", error))?,
                records: rows.len(),
            },
            ExportFormat::Csv => ExportFile {
                file_name: EXPORT_CSV_FILE_NAME,
                bytes: render_csv(&rows)?,
                records: rows.len(),
            },
        };
        tracing::info!(
            event = "file_export",
            chat_id,
            count = file.records,
            format = file.file_name,
            "export file built"
        );
        Ok(Some(file))
    }

    async fn load_chat_today(
        &self,
        conn: &mut impl ChatRepository,
        chat_id: i64,
        now: DateTime<Utc>,
    ) -> Result<NaiveDate, AppError> {
        let timezone = conn
            .get_chat(chat_id)
            .await
            .map_err(AppError::from_storage)?
            .map_or(self.chat_defaults.timezone, |chat| chat.timezone);
        Ok(now.with_timezone(&timezone).date_naive())
    }
}

/// Every record of the chat: `ok` nearest first, then `needs_review` by id.
async fn load_all_records(
    conn: &mut impl BirthdayRepository,
    chat_id: i64,
    today: NaiveDate,
) -> Result<Vec<Birthday>, AppError> {
    let ok = conn
        .count_ok_birthdays(chat_id)
        .await
        .map_err(AppError::from_storage)?;
    let review = conn
        .count_needs_review_birthdays(chat_id)
        .await
        .map_err(AppError::from_storage)?;
    let limit = |count: u64| u32::try_from(count).unwrap_or(u32::MAX);
    let mut records = conn
        .list_birthdays_page(chat_id, today, 0, limit(ok))
        .await
        .map_err(AppError::from_storage)?;
    records.extend(
        conn.list_needs_review_birthdays(chat_id, 0, limit(review))
            .await
            .map_err(AppError::from_storage)?,
    );
    Ok(records)
}

/// Name keys, days and months of the chat's records with a date.
async fn load_existing_keys(
    conn: &mut impl BirthdayRepository,
    chat_id: i64,
    today: NaiveDate,
) -> Result<HashSet<DuplicateKey>, AppError> {
    Ok(load_all_records(conn, chat_id, today)
        .await?
        .into_iter()
        .filter_map(|record| Some((record.name_key, record.day?, record.month?)))
        .collect())
}

/// Switches reminders on if never set; an explicit choice is not touched.
async fn enable_if_unset(
    conn: &mut impl ChatRepository,
    chat_id: i64,
    now: DateTime<Utc>,
) -> Result<Option<AutoEnabled>, AppError> {
    let chat = conn
        .get_chat(chat_id)
        .await
        .map_err(AppError::from_storage)?
        .ok_or_else(|| AppError::internal("services.files.chat_row", StorageError::NotFound))?;
    if chat.notifications_enabled.is_some() {
        return Ok(None);
    }
    let resume_date = resume_last_processed(now, chat.timezone, chat.notify_minute);
    let switched = conn
        .enable_chat_notifications_if_unset(chat_id, resume_date, now)
        .await
        .map_err(AppError::from_storage)?;
    Ok(switched.then_some(AutoEnabled {
        timezone: chat.timezone,
        notify_minute: chat.notify_minute,
    }))
}

// --- export rendering -----------------------------------------------------------

/// One record as exported.
struct ExportRecord {
    name: String,
    /// `DD-MM`, empty when the record has no valid date.
    date: String,
    year: Option<u16>,
    username: Option<String>,
    notes: Option<String>,
}

impl ExportRecord {
    fn of(record: &Birthday) -> Self {
        let date = record
            .day_month()
            .map(|dm| format!("{:02}-{:02}", dm.day(), dm.month()))
            .unwrap_or_default();
        Self {
            name: record.name.as_str().to_owned(),
            date,
            year: record.year,
            username: record.username.as_ref().map(|u| u.as_str().to_owned()),
            notes: record.notes.as_ref().map(|n| n.as_str().to_owned()),
        }
    }
}

#[derive(Serialize)]
struct JsonOut<'a> {
    format: &'static str,
    version: u64,
    birthdays: Vec<JsonEntryOut<'a>>,
}

#[derive(Serialize)]
struct JsonEntryOut<'a> {
    name: &'a str,
    date: &'a str,
    year: Option<u16>,
    username: Option<&'a str>,
    notes: Option<&'a str>,
}

fn render_json(rows: &[ExportRecord]) -> Result<Vec<u8>, serde_json::Error> {
    let out = JsonOut {
        format: JSON_FORMAT_TAG,
        version: JSON_VERSION,
        birthdays: rows
            .iter()
            .map(|row| JsonEntryOut {
                name: &row.name,
                date: &row.date,
                year: row.year,
                username: row.username.as_deref(),
                notes: row.notes.as_deref(),
            })
            .collect(),
    };
    let mut bytes = serde_json::to_vec_pretty(&out)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Whether a leading `'` followed by `next` is the guard put by [`csv_safe`].
fn is_formula_or_quote(next: char) -> bool {
    CSV_INJECTION_PREFIXES.contains(&next) || next == '\''
}

/// A CSV cell with the formula-injection guard.
///
/// Spreadsheets may split a cell by their own list separator, so every segment after
/// `;` or `,` is guarded, and existing `'` guards are escaped to survive a round trip.
fn csv_safe(cell: &str) -> Cow<'_, str> {
    let mut out = String::with_capacity(cell.len().saturating_add(1));
    let mut changed = false;
    let mut at_start = true;
    let mut chars = cell.chars().peekable();
    while let Some(c) = chars.next() {
        if at_start {
            if c == ' ' {
                out.push(c);
                continue;
            }
            at_start = false;
            let guard = CSV_INJECTION_PREFIXES.contains(&c)
                || (c == '\'' && chars.peek().is_some_and(|&next| is_formula_or_quote(next)));
            if guard {
                out.push('\'');
                changed = true;
            }
        }
        out.push(c);
        if CSV_SEGMENT_SEPARATORS.contains(&c) {
            at_start = true;
        }
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(cell)
    }
}

/// Writes `records` as CSV with a BOM and `header`, guarding every cell.
fn write_csv<'a, I>(header: &[&str], records: I) -> Result<Vec<u8>, AppError>
where
    I: IntoIterator<Item = Vec<&'a str>>,
{
    let internal = |error: csv::Error| AppError::internal("services.files.render_csv", error);
    let mut writer = csv::WriterBuilder::new().from_writer(UTF8_BOM.to_vec());
    writer.write_record(header).map_err(internal)?;
    for record in records {
        writer
            .write_record(record.iter().map(|cell| csv_safe(cell).into_owned()))
            .map_err(internal)?;
    }
    writer
        .into_inner()
        .map_err(|error| AppError::internal("services.files.render_csv", error.into_error()))
}

fn render_csv(rows: &[ExportRecord]) -> Result<Vec<u8>, AppError> {
    let years: Vec<String> = rows
        .iter()
        .map(|row| row.year.map(|y| y.to_string()).unwrap_or_default())
        .collect();
    write_csv(
        &CSV_EXPORT_HEADER,
        rows.iter().zip(years.iter()).map(|(row, year)| {
            vec![
                row.name.as_str(),
                row.date.as_str(),
                year.as_str(),
                row.username.as_deref().unwrap_or(""),
                row.notes.as_deref().unwrap_or(""),
            ]
        }),
    )
}

/// The import template: a CSV with two synthetic example rows that import as valid records.
pub fn build_template(lang: Lang) -> Result<ExportFile, AppError> {
    // The username matches the example name of the language.
    let username = match lang {
        Lang::Ru => "ivan_ivanov",
        Lang::En => "john_smith",
    };
    let rows: [[&str; 4]; 2] = [
        [
            i18n::template(lang, Key::ImportTemplateSampleName1),
            "25-09",
            "1990",
            username,
        ],
        [
            i18n::template(lang, Key::ImportTemplateSampleName2),
            "01.03",
            "",
            "",
        ],
    ];
    let bytes = write_csv(&CSV_TEMPLATE_HEADER, rows.iter().map(|row| row.to_vec()))?;
    Ok(ExportFile {
        file_name: TEMPLATE_FILE_NAME,
        bytes,
        records: rows.len(),
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use teloxide::types::{FileId, FileUniqueId};

    use super::*;
    use crate::dialog::{DialogKey, DialogTtl};
    use crate::services::birthdays::{BirthdayService, DuplicatePolicy, NewRecord};
    use crate::storage::birthdays::BirthdayStatus;
    use crate::storage::chats::ChatKind;
    use crate::storage::sqlite::SqliteStorage;
    use crate::storage::test_util::{db, now};
    use crate::telegram::errors::{codes, ErrorKind};
    use crate::telegram::fake::Method;
    use crate::telegram::FakeTelegram;

    const MAX: u64 = 262_144;
    const CHAT: i64 = -100_4242;
    const ACTOR: i64 = 777;
    /// The year of `now()` (2026-03-14) in the default time zone.
    const YEAR: i32 = 2026;

    const TARGET: ChatTarget<'static> = ChatTarget {
        chat_id: CHAT,
        kind: ChatKind::Supergroup,
        language_code: None,
    };

    fn meta(id: &str, size: u32) -> FileMeta {
        FileMeta {
            id: FileId(id.to_owned()),
            unique_id: FileUniqueId(format!("u-{id}")),
            size,
        }
    }

    fn limits() -> Limits {
        Limits::default()
    }

    fn json_of_len(len: usize) -> Vec<u8> {
        // Synthetic content only.
        let mut bytes = testdata!("services_files/import_v1_empty.json")
            .trim_end()
            .as_bytes()
            .to_vec();
        bytes.resize(len, b' ');
        bytes
    }

    fn service(db: &SqliteStorage) -> FileService<SqliteStorage> {
        FileService::new(db.clone(), Limits::default(), ChatDefaults::default())
    }

    fn fixture(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap()
    }

    fn json(text: &str) -> ParsedFile {
        parse_file(FileKind::Json, text.as_bytes(), 500).unwrap()
    }

    fn csv(text: &str) -> ParsedFile {
        parse_file(FileKind::Csv, text.as_bytes(), 500).unwrap()
    }

    fn problems(validated: &Validated) -> Vec<(RowPosition, &'static str)> {
        validated
            .rejected
            .iter()
            .map(|r| (r.position, r.problem.code()))
            .collect()
    }

    /// Starts an import-confirm dialog with `rows` (the chat row must exist).
    async fn confirm_dialog(db: &SqliteStorage, rows: Vec<ImportRow>) -> ActiveDialog {
        confirm_dialog_at(db, rows, now()).await
    }

    /// [`confirm_dialog`] at the moment `at`.
    async fn confirm_dialog_at(
        db: &SqliteStorage,
        rows: Vec<ImportRow>,
        at: DateTime<Utc>,
    ) -> ActiveDialog {
        let now = || at;
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(
            CHAT,
            ChatKind::Supergroup,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        let active = dialog::start(
            &mut tx,
            DialogKey::user(CHAT, ACTOR),
            Dialog::ImportConfirm { rows },
            DialogTtl::default(),
            now(),
        )
        .await
        .unwrap();
        Transaction::commit(tx).await.unwrap();
        active
    }

    fn synthetic_rows(count: usize) -> Vec<ImportRow> {
        (0..count)
            .map(|i| ImportRow {
                name: format!("Персонаж {i}"),
                day: u8::try_from(i % 28 + 1).unwrap(),
                month: u8::try_from(i % 12 + 1).unwrap(),
                year: None,
                username: None,
                note: None,
            })
            .collect()
    }

    async fn count(db: &SqliteStorage, sql: &str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(db.pool()).await.unwrap()
    }

    // --- download ---------------------------------------------------------------

    #[test]
    fn default_limit_is_256_kib() {
        assert_eq!(limits().max_import_file_bytes, MAX);
    }

    #[tokio::test]
    async fn file_300_kib_rejected_without_get_file() {
        let fake = FakeTelegram::new();
        fake.set_file("big", json_of_len(300 * 1024));
        let error = download_document(&fake, &meta("big", 300 * 1024), &limits())
            .await
            .unwrap_err();
        assert!(matches!(error, FileError::TooLarge { max_bytes: MAX }));
        assert_eq!(fake.get_file_calls(), 0);
        assert_eq!(fake.download_calls(), 0);
        assert!(fake.calls().is_empty());
    }

    #[tokio::test]
    async fn file_of_limit_plus_one_rejected_without_get_file() {
        let fake = FakeTelegram::new();
        fake.set_file("edge", json_of_len(262_145));
        let error = download_document(&fake, &meta("edge", 262_145), &limits())
            .await
            .unwrap_err();
        assert!(matches!(error, FileError::TooLarge { max_bytes: MAX }));
        assert_eq!(fake.get_file_calls(), 0);
    }

    #[tokio::test]
    async fn file_at_limit_is_downloaded_in_memory() {
        let fake = FakeTelegram::new();
        let content = json_of_len(262_144);
        fake.set_file("ok", content.clone());
        let bytes = download_document(&fake, &meta("ok", 262_144), &limits())
            .await
            .unwrap();
        assert_eq!(bytes, content);
        assert_eq!(fake.get_file_calls(), 1);
        assert_eq!(fake.download_calls(), 1);
    }

    #[tokio::test]
    async fn missing_declared_size_is_rejected() {
        // teloxide fills a missing `file_size` with `u32::MAX`.
        let fake = FakeTelegram::new();
        fake.set_file("nosize", json_of_len(10));
        let error = download_document(&fake, &meta("nosize", u32::MAX), &limits())
            .await
            .unwrap_err();
        assert!(matches!(error, FileError::TooLarge { .. }));
        assert_eq!(fake.get_file_calls(), 0);
    }

    #[tokio::test]
    async fn get_file_size_above_limit_stops_before_download() {
        let fake = FakeTelegram::new();
        fake.set_file_with_size("grown", 400 * 1024, json_of_len(10));
        let error = download_document(&fake, &meta("grown", 10), &limits())
            .await
            .unwrap_err();
        assert!(matches!(error, FileError::TooLarge { max_bytes: MAX }));
        assert_eq!(fake.get_file_calls(), 1);
        assert_eq!(fake.download_calls(), 0);
    }

    #[tokio::test]
    async fn lying_size_cut_by_download_limit() {
        // Both sizes say 10 bytes, the content is 1 MiB.
        let fake = FakeTelegram::new();
        fake.set_file_with_size("liar", 10, vec![b'x'; 1024 * 1024]);
        let error = download_document(&fake, &meta("liar", 10), &limits())
            .await
            .unwrap_err();
        assert!(matches!(error, FileError::TooLarge { max_bytes: MAX }));
        assert_eq!(fake.download_calls(), 1);
    }

    #[tokio::test]
    async fn configured_limit_is_used() {
        let fake = FakeTelegram::new();
        fake.set_file("small", json_of_len(2048));
        let small = Limits {
            max_import_file_bytes: 1024,
            ..Limits::default()
        };
        let error = download_document(&fake, &meta("small", 2048), &small)
            .await
            .unwrap_err();
        assert!(matches!(error, FileError::TooLarge { max_bytes: 1024 }));
        assert_eq!(fake.get_file_calls(), 0);
    }

    #[tokio::test]
    async fn api_errors_are_passed_through_classified() {
        let fake = FakeTelegram::new();
        fake.set_file("net", json_of_len(100));
        fake.fail_next(
            Method::GetFile,
            None,
            ApiError::transient(codes::NETWORK),
            1,
        );
        let error = download_document(&fake, &meta("net", 100), &limits())
            .await
            .unwrap_err();
        let FileError::Telegram(api) = error else {
            panic!("expected a Telegram error, got {error:?}");
        };
        assert_eq!(api.kind(), ErrorKind::Transient);

        fake.fail_next(
            Method::Download,
            None,
            ApiError::transient(codes::TIMEOUT),
            1,
        );
        let error = download_document(&fake, &meta("net", 100), &limits())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            FileError::Telegram(source) if source == ApiError::transient(codes::TIMEOUT)
        ));

        let error = download_document(&fake, &meta("unknown", 100), &limits())
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            FileError::Telegram(source) if source == ApiError::permanent(codes::BAD_FILE)
        ));
    }

    #[test]
    fn file_errors_map_to_app_errors() {
        let app = AppError::from_file(FileError::TooLarge { max_bytes: MAX });
        assert!(matches!(
            app,
            AppError::User(UserError::FileTooLarge { max_bytes: MAX })
        ));
        let app = AppError::from_file(FileError::Telegram(ApiError::transient(codes::NETWORK)));
        let AppError::Internal(internal) = app else {
            panic!("expected an internal error");
        };
        assert_eq!(internal.context(), "files.download");
    }

    // --- detection --------------------------------------------------------------

    #[test]
    fn detect_kind_by_name_mime_and_content() {
        type Case<'a> = (Option<&'a str>, Option<&'a str>, &'a [u8], Option<FileKind>);
        let cases: [Case<'_>; 9] = [
            (Some("a.JSON"), None, b"", Some(FileKind::Json)),
            (Some("list.csv"), None, b"{", Some(FileKind::Csv)),
            (None, Some("application/json"), b"", Some(FileKind::Json)),
            (Some("x.txt"), Some("text/csv"), b"", Some(FileKind::Csv)),
            (
                Some("x.txt"),
                None,
                testdata_bytes!("services_files/import_v1_empty_with_bom.json"),
                Some(FileKind::Json),
            ),
            (None, None, b"Name,Date\nA,01.01", Some(FileKind::Csv)),
            (Some("photo.png"), Some("image/png"), b"\x89PNG", None),
            (None, None, b"", None),
            (None, None, b"hello world", None),
        ];
        for (name, mime, bytes, expected) in cases {
            assert_eq!(
                detect_kind(name, mime, bytes),
                expected,
                "{name:?} {mime:?}"
            );
        }
    }

    // --- JSON -------------------------------------------------------------------

    #[test]
    fn json_v2_is_parsed_and_validated() {
        let parsed = json(testdata!("services_files/import_v2.json"));
        assert_eq!(parsed.format, SourceFormat::JsonV2);
        assert!(parsed.ignored_fields.is_empty());
        let validated = validate(&parsed, YEAR);
        assert!(validated.rejected.is_empty());
        assert_eq!(
            validated.rows,
            vec![
                ImportRow {
                    name: "Тестовый Персонаж".into(),
                    day: 25,
                    month: 9,
                    year: Some(1990),
                    username: Some("test_user".into()),
                    note: None,
                },
                ImportRow {
                    name: "Второй Персонаж".into(),
                    day: 1,
                    month: 1,
                    year: None,
                    username: None,
                    note: None,
                },
            ]
        );
    }

    #[test]
    fn v2_unknown_field_rejected_with_json_path() {
        let error = parse_file(
            FileKind::Json,
            testdata_bytes!("services_files/import_v2_unknown_record_field.json"),
            500,
        )
        .unwrap_err();
        assert_eq!(
            error,
            ParseError::JsonUnknownField {
                path: "birthdays[1].note".into()
            }
        );
        let error = parse_file(
            FileKind::Json,
            testdata_bytes!("services_files/import_v2_unknown_top_level_field.json"),
            500,
        )
        .unwrap_err();
        assert_eq!(
            error,
            ParseError::JsonUnknownField {
                path: "extra".into()
            }
        );
    }

    #[test]
    fn v2_strict_types_versions_and_required_fields() {
        let cases: [(&str, ParseError); 7] = [
            (
                testdata!("services_files/import_v2_without_version.json"),
                ParseError::JsonMissingField {
                    path: "version".into(),
                },
            ),
            (
                testdata!("services_files/import_v2_unsupported_version.json"),
                ParseError::JsonInvalidValue {
                    path: "version".into(),
                },
            ),
            (
                testdata!("services_files/import_v2_foreign_format.json"),
                ParseError::JsonInvalidValue {
                    path: "format".into(),
                },
            ),
            (
                testdata!("services_files/import_v2_record_without_name.json"),
                ParseError::JsonMissingField {
                    path: "birthdays[0].name".into(),
                },
            ),
            (
                testdata!("services_files/import_v2_year_as_string.json"),
                ParseError::JsonInvalidValue {
                    path: "birthdays[0].year".into(),
                },
            ),
            (
                testdata!("services_files/import_v2_record_not_object.json"),
                ParseError::JsonInvalidValue {
                    path: "birthdays[0]".into(),
                },
            ),
            (
                testdata!("services_files/top_level_array.json"),
                ParseError::JsonInvalidValue { path: "$".into() },
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(
                parse_file(FileKind::Json, text.as_bytes(), 500).unwrap_err(),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn v1_extra_field_is_imported_with_warning() {
        let parsed = json(testdata!("services_files/import_v1_extra_fields.json"));
        assert_eq!(parsed.format, SourceFormat::JsonV1);
        assert_eq!(parsed.ignored_fields, ["chat", "note"]);
        let validated = validate(&parsed, YEAR);
        assert!(validated.rejected.is_empty());
        assert_eq!(validated.rows.len(), 2);
        assert_eq!(validated.rows[0].username.as_deref(), Some("test_user"));
        assert_eq!(validated.rows[1].year, Some(1990));
    }

    #[test]
    fn v1_ignored_fields_are_capped_and_sanitized() {
        let mut file = fixture(testdata!("services_files/import_v1_single_record.json"));
        for i in 0..15 {
            file["birthdays"][0][format!("f{i:02}")] = 1.into();
        }
        file["y\u{7}".to_owned() + &"z".repeat(40)] = 1.into();
        let parsed = json(&file.to_string());
        assert_eq!(parsed.ignored_fields.len(), MAX_IGNORED_FIELDS);
        for field in &parsed.ignored_fields {
            assert!(field.chars().count() <= SHOWN_VALUE_MAX_CHARS + 1);
            assert!(!field.chars().any(char::is_control));
        }
    }

    #[test]
    fn v1_missing_username_and_name_are_row_problems() {
        let validated = validate(
            &json(testdata!(
                "services_files/import_v1_record_without_name.json"
            )),
            YEAR,
        );
        assert_eq!(
            problems(&validated),
            [(RowPosition::Record(1), "name_empty")]
        );
        assert_eq!(validated.rows.len(), 1);
    }

    #[test]
    fn json_syntax_error_reports_position() {
        let error =
            parse_file(FileKind::Json, b"{\n  \"birthdays\": [\n    {,\n", 500).unwrap_err();
        assert!(
            matches!(error, ParseError::JsonSyntax { line: 3, .. }),
            "{error:?}"
        );
        assert_eq!(
            parse_file(FileKind::Json, b"\xff\xfe{}", 500).unwrap_err(),
            ParseError::NotUtf8
        );
    }

    #[test]
    fn json_rows_limit() {
        let item = fixture(testdata!("services_files/import_v1_record.json"));
        let file = |n: usize| {
            let mut file = fixture(testdata!("services_files/import_v1_empty.json"));
            file["birthdays"] = serde_json::Value::Array(vec![item.clone(); n]);
            file.to_string()
        };
        assert_eq!(
            parse_file(FileKind::Json, file(500).as_bytes(), 500)
                .unwrap()
                .rows
                .len(),
            500
        );
        assert_eq!(
            parse_file(FileKind::Json, file(501).as_bytes(), 500).unwrap_err(),
            ParseError::TooManyRows { max: 500 }
        );
    }

    // --- CSV --------------------------------------------------------------------

    #[test]
    fn csv_with_and_without_bom() {
        let text = "name,date,year,username\nТестовый Персонаж,25.09,1990,@test_user\n";
        for bytes in [
            text.as_bytes().to_vec(),
            [UTF8_BOM, text.as_bytes()].concat(),
        ] {
            let parsed = parse_file(FileKind::Csv, &bytes, 500).unwrap();
            assert_eq!(parsed.format, SourceFormat::Csv);
            let validated = validate(&parsed, YEAR);
            assert!(validated.rejected.is_empty());
            assert_eq!(
                validated.rows,
                vec![ImportRow {
                    name: "Тестовый Персонаж".into(),
                    day: 25,
                    month: 9,
                    year: Some(1990),
                    username: Some("test_user".into()),
                    note: None,
                }]
            );
        }
    }

    #[test]
    fn csv_columns_in_any_order_semicolon_and_quotes() {
        let parsed = csv("Date;NAME\n\"01.02\";\"Тестовый Персонаж\"\n\n;\n");
        let validated = validate(&parsed, YEAR);
        assert_eq!(validated.rows.len(), 1);
        assert_eq!(validated.rows[0].name, "Тестовый Персонаж");
        assert_eq!((validated.rows[0].day, validated.rows[0].month), (1, 2));
    }

    #[test]
    fn csv_header_errors_reject_the_file() {
        let cases: [(&str, ParseError); 5] = [
            (
                "name,birthday\nА,01.01",
                ParseError::CsvUnknownColumn {
                    column: "birthday".into(),
                },
            ),
            ("name,year\nА,1990", ParseError::CsvHeader),
            (
                "name,date,Name\nА,01.01,Б",
                ParseError::CsvDuplicateColumn {
                    column: "name".into(),
                },
            ),
            ("", ParseError::CsvHeader),
            (
                "Иван Иванов,01.01\n",
                ParseError::CsvUnknownColumn {
                    column: "Иван Иванов".into(),
                },
            ),
        ];
        for (text, expected) in cases {
            assert_eq!(
                parse_file(FileKind::Csv, text.as_bytes(), 500).unwrap_err(),
                expected,
                "{text}"
            );
        }
    }

    #[test]
    fn csv_wrong_cell_count_rejects_only_the_row() {
        let validated = validate(
            &csv("name,date\nА,01.01\nБ,02.02,лишнее\nВ\nГ,03.03\n"),
            YEAR,
        );
        assert_eq!(validated.rows.len(), 2);
        assert_eq!(
            problems(&validated),
            [
                (RowPosition::Line(3), "columns"),
                (RowPosition::Line(4), "columns")
            ]
        );
    }

    #[test]
    fn csv_rows_limit_and_utf8() {
        let file = |n: usize| {
            let mut text = String::from("name,date\n");
            for _ in 0..n {
                text.push_str("А,01.01\n");
            }
            text
        };
        assert_eq!(csv(&file(500)).rows.len(), 500);
        assert_eq!(
            parse_file(FileKind::Csv, file(501).as_bytes(), 500).unwrap_err(),
            ParseError::TooManyRows { max: 500 }
        );
        assert_eq!(
            parse_file(FileKind::Csv, b"name,date\n\xC0\xC1,01.01", 500).unwrap_err(),
            ParseError::NotUtf8
        );
    }

    // --- row validation ---------------------------------------------------------

    #[test]
    fn rows_are_validated_with_reasons() {
        let text = "name,date,year,username,notes\n\
                    Тестовый Персонаж,01.01,,,\n\
                    Иван,31.02,,,\n\
                    Иван,12-25,,,\n\
                    @ivan,01.01,,,\n\
                    http://x.y,01.01,,,\n\
                    ,01.01,,,\n\
                    Иван,,,,\n\
                    Иван,01.01,2099,,\n\
                    Иван,29.02,2023,,\n\
                    Иван,01.01.1990,1991,,\n\
                    Иван,01.01,,abc,\n\
                    Иван,01.01,,,\u{7}\n\
                    Иван,٠١-٠١,,,\n";
        let validated = validate(&csv(text), YEAR);
        assert_eq!(validated.rows.len(), 1);
        assert_eq!(
            problems(&validated),
            [
                (RowPosition::Line(3), "date_invalid"),
                (RowPosition::Line(4), "date_invalid"),
                (RowPosition::Line(5), "name_chars"),
                (RowPosition::Line(6), "name_chars"),
                (RowPosition::Line(7), "name_empty"),
                (RowPosition::Line(8), "date_empty"),
                (RowPosition::Line(9), "year_invalid"),
                (RowPosition::Line(10), "year_invalid"),
                (RowPosition::Line(11), "year_invalid"),
                (RowPosition::Line(12), "username_invalid"),
                (RowPosition::Line(13), "note_invalid"),
                (RowPosition::Line(14), "date_invalid"),
            ]
        );
        let RowProblem::DateInvalid { shown } = &validated.rejected[0].problem else {
            panic!("expected a date problem");
        };
        assert_eq!(shown, "31.02");
    }

    #[test]
    fn name_of_65_graphemes_is_rejected() {
        let ok = "А".repeat(64);
        let long = "А".repeat(65);
        let validated = validate(
            &csv(&format!("name,date\n{ok},01.01\n{long},01.01\n")),
            YEAR,
        );
        assert_eq!(validated.rows.len(), 1);
        assert_eq!(
            problems(&validated),
            [(RowPosition::Line(3), "name_too_long")]
        );
    }

    #[test]
    fn debug_hides_values() {
        let problem = RowProblem::DateInvalid {
            shown: "31.02".into(),
        };
        assert!(!format!("{problem:?}").contains("31.02"));
        let error = ParseError::JsonUnknownField {
            path: "birthdays[0].secret".into(),
        };
        assert!(!format!("{error:?}").contains("secret"));
        assert!(!error.to_string().contains("secret"));
        let parsed = csv("name,date\nТестовый Персонаж,01.01\n");
        assert!(!format!("{parsed:?}").contains("Персонаж"));
    }

    #[test]
    fn shown_strips_controls_and_truncates() {
        assert_eq!(shown(" a\u{0}b\u{202e}c "), "a?b?c");
        let long = "x".repeat(40);
        assert_eq!(shown(&long), format!("{}…", "x".repeat(32)));
    }

    // --- preview and confirmation (DB) ----------------------------------------

    #[tokio::test]
    async fn preview_counts_duplicates_in_chat_and_in_file() {
        let db = db().await;
        let birthdays =
            BirthdayService::new(db.clone(), Limits::default(), ChatDefaults::default());
        birthdays
            .add(
                &TARGET,
                Some(ACTOR),
                &NewRecord::parse_line("Тестовый Персонаж, 01.01", YEAR).unwrap(),
                DuplicatePolicy::Allow,
                now(),
            )
            .await
            .unwrap();
        let parsed = csv(
            "name,date\nтестовый  персонаж,01.01\nДругой Персонаж,02.02\nДругой Персонаж,02.02\nТретий,03.03\n",
        );
        let preview = service(&db).preview(CHAT, &parsed, now()).await.unwrap();
        assert_eq!(preview.rows.len(), 4);
        assert_eq!(preview.duplicates, 2);
        assert_eq!(preview.current, 1);
        assert!(preview.is_within_quota());
        assert_eq!(count(&db, "SELECT COUNT(*) FROM birthdays").await, 1);
    }

    #[tokio::test]
    async fn three_valid_two_invalid_import_exactly_three() {
        let db = db().await;
        let parsed = csv(
            "name,date\nПервый,01.01\nВторой,31.02\nТретий,03.03\n@bad,04.04\nЧетвёртый,05.05\n",
        );
        let preview = service(&db).preview(CHAT, &parsed, now()).await.unwrap();
        assert_eq!(preview.rows.len(), 3);
        assert_eq!(
            preview
                .rejected
                .iter()
                .map(|r| r.position)
                .collect::<Vec<_>>(),
            [RowPosition::Line(3), RowPosition::Line(5)]
        );
        let dialog = confirm_dialog(&db, preview.rows.clone()).await;
        let outcome = service(&db)
            .confirm(&TARGET, Some(ACTOR), &dialog, now())
            .await
            .unwrap();
        assert!(matches!(outcome, ConfirmOutcome::Imported { count: 3, .. }));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM birthdays").await, 3);
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM birthdays WHERE source = 'file'").await,
            3
        );
        assert_eq!(count(&db, "SELECT COUNT(*) FROM dialogs").await, 0);
    }

    #[tokio::test]
    async fn import_writes_exactly_one_journal_row() {
        let db = db().await;
        let dialog = confirm_dialog(&db, synthetic_rows(5)).await;
        service(&db)
            .confirm(&TARGET, Some(ACTOR), &dialog, now())
            .await
            .unwrap();
        assert_eq!(count(&db, "SELECT COUNT(*) FROM change_log").await, 1);
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM change_log WHERE action = 'import' AND entity_id IS NULL \
                 AND actor_user_id = 777"
            )
            .await,
            1
        );
    }

    #[tokio::test]
    async fn quota_exceeded_rejects_whole_import() {
        let db = db().await;
        let small = Limits {
            max_birthdays_per_chat: 5,
            ..Limits::default()
        };
        let files = FileService::new(db.clone(), small, ChatDefaults::default());
        let parsed = csv("name,date\nА,01.01\nБ,02.02\nВ,03.03\nГ,04.04\nД,05.05\nЕ,06.06\n");
        let preview = files.preview(CHAT, &parsed, now()).await.unwrap();
        assert!(!preview.is_within_quota());
        // The quota is also enforced at confirmation (a concurrent add).
        let dialog = confirm_dialog(&db, preview.rows.clone()).await;
        let outcome = files
            .confirm(&TARGET, Some(ACTOR), &dialog, now())
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            ConfirmOutcome::QuotaExceeded {
                current: 0,
                incoming: 6,
                limit: 5
            }
        ));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM birthdays").await, 0);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM change_log").await, 0);
        // The dialog is used up: no second attempt with the same button.
        assert_eq!(count(&db, "SELECT COUNT(*) FROM dialogs").await, 0);
        let chat = {
            let mut conn = db.session().await.unwrap();
            conn.get_chat(CHAT).await.unwrap().unwrap()
        };
        assert_eq!(chat.notifications_enabled, None);
    }

    #[tokio::test]
    async fn import_is_outside_the_hourly_limit() {
        let db = db().await;
        let birthdays =
            BirthdayService::new(db.clone(), Limits::default(), ChatDefaults::default());
        for i in 0..90 {
            let line = format!("Ручной Персонаж {i}, {:02}.{:02}", i % 28 + 1, i % 12 + 1);
            birthdays
                .add(
                    &TARGET,
                    Some(ACTOR),
                    &NewRecord::parse_line(&line, YEAR).unwrap(),
                    DuplicatePolicy::Allow,
                    now(),
                )
                .await
                .unwrap();
        }
        let dialog = confirm_dialog(&db, synthetic_rows(300)).await;
        let outcome = service(&db)
            .confirm(&TARGET, Some(ACTOR), &dialog, now())
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            ConfirmOutcome::Imported { count: 300, .. }
        ));
        // `/add` right after the import is not blocked by the 100/h limit.
        for i in 0..10 {
            let line = format!("После Импорта {i}, 01.01");
            let added = birthdays
                .add(
                    &TARGET,
                    Some(ACTOR),
                    &NewRecord::parse_line(&line, YEAR).unwrap(),
                    DuplicatePolicy::Allow,
                    now(),
                )
                .await;
            assert!(added.is_ok(), "add {i} after import");
        }
        assert_eq!(count(&db, "SELECT COUNT(*) FROM birthdays").await, 400);
    }

    #[tokio::test]
    async fn import_auto_enables_unset_chat_only() {
        let db = db().await;
        let dialog = confirm_dialog(&db, synthetic_rows(2)).await;
        let outcome = service(&db)
            .confirm(&TARGET, Some(ACTOR), &dialog, now())
            .await
            .unwrap();
        let ConfirmOutcome::Imported { auto_enabled, .. } = outcome else {
            panic!("expected an import");
        };
        let enabled = auto_enabled.unwrap();
        assert_eq!(enabled.notify_minute, ChatDefaults::default().notify_minute);
        let chat = {
            let mut conn = db.session().await.unwrap();
            conn.get_chat(CHAT).await.unwrap().unwrap()
        };
        assert_eq!(chat.notifications_enabled, Some(true));

        // An explicit 0 is never switched on by an import.
        {
            let mut tx = db.begin().await.unwrap();
            tx.set_chat_notifications_enabled(CHAT, false, now())
                .await
                .unwrap();
            Transaction::commit(tx).await.unwrap();
        }
        let dialog = confirm_dialog(&db, synthetic_rows(1)).await;
        let outcome = service(&db)
            .confirm(&TARGET, Some(ACTOR), &dialog, now())
            .await
            .unwrap();
        assert!(matches!(
            outcome,
            ConfirmOutcome::Imported {
                auto_enabled: None,
                ..
            }
        ));
        let chat = {
            let mut conn = db.session().await.unwrap();
            conn.get_chat(CHAT).await.unwrap().unwrap()
        };
        assert_eq!(chat.notifications_enabled, Some(false));
    }

    #[tokio::test]
    async fn import_resume_before_and_after_slot() {
        let yesterday = NaiveDate::from_ymd_opt(2026, 3, 13).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 3, 14).unwrap();
        let frozen = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        // 08:00 MSK is before the 10:00 slot, 15:00 MSK is after it.
        for (hour, expected) in [(5, yesterday), (12, today)] {
            let at = Utc.with_ymd_and_hms(2026, 3, 14, hour, 0, 0).unwrap();
            let db = db().await;
            let dialog = confirm_dialog_at(&db, synthetic_rows(1), at).await;
            service(&db)
                .confirm(&TARGET, Some(ACTOR), &dialog, at)
                .await
                .unwrap();
            let chat = {
                let mut conn = db.session().await.unwrap();
                conn.get_chat(CHAT).await.unwrap().unwrap()
            };
            assert_eq!(chat.notifications_enabled, Some(true), "{hour}");
            assert_eq!(chat.last_processed_date, Some(expected), "{hour}");
        }
        // An explicit flag keeps the date.
        for enabled in [false, true] {
            let at = Utc.with_ymd_and_hms(2026, 3, 14, 5, 0, 0).unwrap();
            let db = db().await;
            let dialog = confirm_dialog_at(&db, synthetic_rows(1), at).await;
            {
                let mut tx = db.begin().await.unwrap();
                tx.set_chat_notifications_enabled(CHAT, enabled, at)
                    .await
                    .unwrap();
                tx.set_chat_last_processed_date(CHAT, frozen).await.unwrap();
                Transaction::commit(tx).await.unwrap();
            }
            service(&db)
                .confirm(&TARGET, Some(ACTOR), &dialog, at)
                .await
                .unwrap();
            let chat = {
                let mut conn = db.session().await.unwrap();
                conn.get_chat(CHAT).await.unwrap().unwrap()
            };
            assert_eq!(chat.notifications_enabled, Some(enabled), "{enabled}");
            assert_eq!(chat.last_processed_date, Some(frozen), "{enabled}");
        }
    }

    #[tokio::test]
    async fn confirmation_is_single_use() {
        let db = db().await;
        let dialog = confirm_dialog(&db, synthetic_rows(3)).await;
        service(&db)
            .confirm(&TARGET, Some(ACTOR), &dialog, now())
            .await
            .unwrap();
        let error = service(&db)
            .confirm(&TARGET, Some(ACTOR), &dialog, now())
            .await
            .unwrap_err();
        assert!(matches!(error, AppError::User(UserError::DialogExpired)));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM birthdays").await, 3);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM change_log").await, 1);
    }

    // --- export -----------------------------------------------------------------

    #[test]
    fn csv_injection_cells_are_prefixed() {
        for cell in ["=1+1", "+7", "-5", "@x", "\tx", "\rx"] {
            assert_eq!(csv_safe(cell), format!("'{cell}"), "{cell:?}");
            assert_eq!(unescape_csv_cell(&csv_safe(cell)), cell);
        }
        for cell in ["Иван", "1990", "", "'quoted", "a=b"] {
            assert_eq!(csv_safe(cell), cell);
        }
        // An existing guard is escaped too, so the import gives back the exact value.
        for (cell, safe) in [("=x", "'=x"), ("'=x", "''=x"), ("''=x", "'''=x")] {
            assert_eq!(csv_safe(cell), safe, "{cell:?}");
            assert_eq!(unescape_csv_cell(&csv_safe(cell)), cell, "{cell:?}");
        }
    }

    #[test]
    fn formula_after_semicolon_is_neutralised() {
        for (cell, safe) in [
            ("x;=1+1", "x;'=1+1"),
            ("1;=HYPERLINK(A1)", "1;'=HYPERLINK(A1)"),
            ("x;=cmd|' /C calc'!A0;", "x;'=cmd|' /C calc'!A0;"),
            ("a, -1; @b", "a, '-1; '@b"),
            ("a;;=b", "a;;'=b"),
            (" =x", " '=x"),
            ("a;'=b", "a;''=b"),
            ("a;'b", "a;'b"),
        ] {
            let escaped = csv_safe(cell);
            assert_eq!(escaped, safe, "{cell:?}");
            assert_eq!(unescape_csv_cell(&escaped), cell, "{cell:?}");
        }
        // No segment, as Excel would split it, starts with a formula character.
        for cell in ["x;=1+1", "1;=HYPERLINK(A1)", "q,+7;-1;@x;\t=y"] {
            let escaped = csv_safe(cell);
            for segment in escaped.split([';', ',']) {
                let segment = segment.trim_start_matches(' ');
                assert!(!segment.starts_with(CSV_INJECTION_PREFIXES), "{escaped:?}");
            }
        }
    }

    #[tokio::test]
    async fn csv_export_guards_segments_and_roundtrips() {
        let db = db().await;
        seed_valid(&db).await;
        seed_invalid(&db).await;
        {
            sqlx::query("UPDATE birthdays SET notes = ? WHERE name = 'O''Brien'")
                .bind("x;=1+1")
                .execute(db.pool())
                .await
                .unwrap();
            sqlx::query("UPDATE birthdays SET notes = ? WHERE source = 'legacy' AND status = 'ok'")
                .bind("1;=HYPERLINK(A1)")
                .execute(db.pool())
                .await
                .unwrap();
        }
        let file = service(&db)
            .export(CHAT, ExportFormat::Csv, now())
            .await
            .unwrap()
            .unwrap();
        let text = std::str::from_utf8(&file.bytes).unwrap();
        assert!(!text.contains(";="), "{text}");
        assert!(text.contains("x;'=1+1"), "{text}");
        assert!(text.contains("1;'=HYPERLINK(A1)"), "{text}");
        let parsed = parse_file(FileKind::Csv, &file.bytes, 500).unwrap();
        let notes: Vec<&str> = parsed
            .rows
            .iter()
            .filter_map(|r| r.notes.as_deref())
            .collect();
        assert!(notes.contains(&"x;=1+1"), "{notes:?}");
    }

    #[tokio::test]
    async fn empty_chat_has_nothing_to_export() {
        let db = db().await;
        assert!(service(&db)
            .export(CHAT, ExportFormat::Json, now())
            .await
            .unwrap()
            .is_none());
    }

    async fn seed_valid(db: &SqliteStorage) {
        let birthdays =
            BirthdayService::new(db.clone(), Limits::default(), ChatDefaults::default());
        for line in [
            "Тестовый Персонаж, 25.09.1990, @test_user",
            "Анна-Мария, 01.01",
            "O'Brien; 29.02.2000",
        ] {
            birthdays
                .add(
                    &TARGET,
                    Some(ACTOR),
                    &NewRecord::parse_line(line, YEAR).unwrap(),
                    DuplicatePolicy::Allow,
                    now(),
                )
                .await
                .unwrap();
        }
        // A note can only be set by an edit; set it in storage directly.
        sqlx::query("UPDATE birthdays SET notes = ? WHERE name = 'Анна-Мария'")
            .bind("=заметка, с \"кавычками\"")
            .execute(db.pool())
            .await
            .unwrap();
    }

    fn sorted(mut rows: Vec<ImportRow>) -> Vec<ImportRow> {
        rows.sort_by(|a, b| a.name.cmp(&b.name));
        rows
    }

    async fn stored_rows(db: &SqliteStorage) -> Vec<ImportRow> {
        let mut conn = db.session().await.unwrap();
        let records = load_all_records(&mut conn, CHAT, now().date_naive())
            .await
            .unwrap();
        sorted(
            records
                .into_iter()
                .filter(|r| r.status == BirthdayStatus::Ok)
                .map(|r| ImportRow {
                    name: r.name.as_str().to_owned(),
                    day: r.day.unwrap(),
                    month: r.month.unwrap(),
                    year: r.year.map(i32::from),
                    username: r.username.map(Username::into_string),
                    note: r.notes.map(Note::into_string),
                })
                .collect(),
        )
    }

    #[tokio::test]
    async fn roundtrip_export_import_gives_identical_set() {
        let db = db().await;
        seed_valid(&db).await;
        // Guard-like notes and formulas after `;` come back unchanged.
        {
            for (name, note) in [
                ("Тестовый Персонаж", "'=x; ''=y"),
                ("O'Brien", "x;=1+1, '@z"),
            ] {
                sqlx::query("UPDATE birthdays SET notes = ? WHERE name = ?")
                    .bind(note)
                    .bind(name)
                    .execute(db.pool())
                    .await
                    .unwrap();
            }
        }
        let expected = stored_rows(&db).await;
        assert_eq!(expected.len(), 3);
        for (format, kind) in [
            (ExportFormat::Json, FileKind::Json),
            (ExportFormat::Csv, FileKind::Csv),
        ] {
            let file = service(&db)
                .export(CHAT, format, now())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(file.records, 3);
            assert_eq!(
                detect_kind(Some(file.file_name), None, &file.bytes),
                Some(kind)
            );
            let parsed = parse_file(kind, &file.bytes, 500).unwrap();
            let validated = validate(&parsed, YEAR);
            assert!(validated.rejected.is_empty(), "{format:?}");
            assert_eq!(sorted(validated.rows.clone()), expected, "{format:?}");

            // Import into an empty chat: the same set.
            let other = db_with_import(&validated.rows).await;
            assert_eq!(stored_rows(&other).await, expected, "{format:?}");
        }
    }

    async fn db_with_import(rows: &[ImportRow]) -> SqliteStorage {
        let db = db().await;
        let dialog = confirm_dialog(&db, rows.to_vec()).await;
        service(&db)
            .confirm(&TARGET, Some(ACTOR), &dialog, now())
            .await
            .unwrap();
        db
    }

    #[tokio::test]
    async fn csv_has_bom_header_and_guards_formulas() {
        let db = db().await;
        seed_valid(&db).await;
        let file = service(&db)
            .export(CHAT, ExportFormat::Csv, now())
            .await
            .unwrap()
            .unwrap();
        assert!(file.bytes.starts_with(UTF8_BOM));
        let text = std::str::from_utf8(&file.bytes[UTF8_BOM.len()..]).unwrap();
        assert_eq!(text.lines().next(), Some("name,date,year,username,notes"));
        assert!(
            text.contains("\"'=заметка, с \"\"кавычками\"\"\""),
            "{text}"
        );
        assert!(text
            .lines()
            .any(|line| line == "Тестовый Персонаж,25-09,1990,test_user,"));
    }

    /// Inserts v1-like records directly (as `scripts/import-v1.py` would).
    async fn seed_invalid(db: &SqliteStorage) {
        let mut tx = db.begin().await.unwrap();
        tx.ensure_chat(
            CHAT,
            ChatKind::Supergroup,
            None,
            &ChatDefaults::default(),
            now(),
        )
        .await
        .unwrap();
        let legacy_new =
            |name: &str, day_month: Option<DayMonth>, review: Option<&'static str>| NewBirthday {
                name: PersonName::from_stored(name.to_owned()),
                day_month,
                year: None,
                username: None,
                notes: None,
                source: BirthdaySource::Legacy,
                review_reason: review,
                warnings: Vec::new(),
                date_set_at: 0,
                created_by: None,
            };
        let broken = legacy_new("Сломанная Дата", None, Some("date_invalid"));
        tx.insert_birthday(CHAT, &broken, now()).await.unwrap();
        let dm = DayMonth::new(5, 5).unwrap();
        tx.insert_birthday(CHAT, &legacy_new(&"Д".repeat(70), Some(dm), None), now())
            .await
            .unwrap();
        tx.insert_birthday(
            CHAT,
            &legacy_new("=1+1, \"Ваня\"", Some(dm), Some("name_charset")),
            now(),
        )
        .await
        .unwrap();
        Transaction::commit(tx).await.unwrap();
    }

    #[tokio::test]
    async fn invalid_records_are_exported_and_rejected_on_import() {
        let db = db().await;
        seed_valid(&db).await;
        seed_invalid(&db).await;
        for (format, kind) in [
            (ExportFormat::Json, FileKind::Json),
            (ExportFormat::Csv, FileKind::Csv),
        ] {
            let file = service(&db)
                .export(CHAT, format, now())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(file.records, 6, "{format:?}");
            let validated = validate(&parse_file(kind, &file.bytes, 500).unwrap(), YEAR);
            assert_eq!(validated.rows.len(), 3, "{format:?}");
            let mut codes: Vec<&str> = validated
                .rejected
                .iter()
                .map(|r| r.problem.code())
                .collect();
            codes.sort_unstable();
            assert_eq!(
                codes,
                ["date_empty", "name_chars", "name_too_long"],
                "{format:?}"
            );
        }
        // A needs_review record without a date is exported with an empty one.
        let file = service(&db)
            .export(CHAT, ExportFormat::Csv, now())
            .await
            .unwrap()
            .unwrap();
        let text = std::str::from_utf8(&file.bytes).unwrap();
        assert!(text.contains("Сломанная Дата,,,,"), "{text}");
    }

    #[tokio::test]
    async fn name_with_comma_quote_and_equals_survives_csv() {
        let db = db().await;
        seed_invalid(&db).await;
        let file = service(&db)
            .export(CHAT, ExportFormat::Csv, now())
            .await
            .unwrap()
            .unwrap();
        let text = std::str::from_utf8(&file.bytes).unwrap();
        assert!(text.contains("\"'=1+1, \"\"Ваня\"\"\""), "{text}");
        let parsed = parse_file(FileKind::Csv, &file.bytes, 500).unwrap();
        let names: Vec<&str> = parsed
            .rows
            .iter()
            .filter_map(|r| r.name.as_deref())
            .collect();
        assert!(names.contains(&"=1+1, \"Ваня\""), "{names:?}");
    }

    #[test]
    fn template_imports_as_two_valid_rows() {
        for lang in Lang::ALL {
            let file = build_template(lang).unwrap();
            assert_eq!(file.file_name, TEMPLATE_FILE_NAME);
            assert!(file.bytes.starts_with(UTF8_BOM));
            let kind = detect_kind(Some(file.file_name), None, &file.bytes).unwrap();
            let validated = validate(&parse_file(kind, &file.bytes, 500).unwrap(), YEAR);
            assert!(validated.rejected.is_empty(), "{lang}");
            assert_eq!(validated.rows.len(), 2, "{lang}");
        }
    }
}
