use std::borrow::Cow;
use std::io::{self, BufWriter, Error, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use atomic_write_file::AtomicWriteFile;
use rust_xlsxwriter::{Format as SheetFormat, Workbook, Worksheet, XlsxError};
use serde_json::Number;
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::completion::quoted;
use crate::db::{Cell, Column, End, Engine, Event, Row, Session};
use crate::text::{grouped, line};
use crate::value::{is_number, literal};

// The text stays in this process, and every paste takes twice its size once more
pub const MAX_COPY_MEGABYTES: usize = 32;
const MAX_SHEET_ROWS: usize = 1_048_576;
// A sheet shows no more digits of a number than these
const SHEET_DIGITS: usize = 15;
// An insert does not know whether its table counts, and MySQL numbers a 0 anew there. The mode
// saved by a load that stopped halfway is still the one to return to
const KEEP_ZERO: &[u8] = b"set @unidb_sql_mode = coalesce(@unidb_sql_mode, @@sql_mode), \
sql_mode = concat_ws(',', nullif(@@sql_mode, ''), 'NO_AUTO_VALUE_ON_ZERO');\n";
const KEEP_ZERO_NO_MORE: &[u8] = b"set sql_mode = @unidb_sql_mode, @unidb_sql_mode = null;\n";
const CANCEL_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    Json,
    JsonLines,
    Sql,
    Xlsx,
    Markdown,
    // Only for the clipboard: what a sheet takes when it is pasted
    Tabs,
}

impl Format {
    pub const FILES: [Self; 6] = [
        Self::Csv,
        Self::Json,
        Self::JsonLines,
        Self::Sql,
        Self::Xlsx,
        Self::Markdown,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::Json => "JSON",
            Self::JsonLines => "JSON Lines",
            Self::Sql => "SQL",
            Self::Xlsx => "XLSX",
            Self::Markdown => "Markdown",
            Self::Tabs => "Text",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::JsonLines => "jsonl",
            Self::Sql => "sql",
            Self::Xlsx => "xlsx",
            Self::Markdown => "md",
            Self::Tabs => "tsv",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Options {
    pub format: Format,
    // Only CSV, XLSX and tabs can go without one
    pub has_header: bool,
    // What CSV writes for a NULL
    pub null_text: String,
    // PostgreSQL gives the numbers of an identity column itself unless the SQL insists
    pub overrides_identity: bool,
}

impl Options {
    pub fn new(format: Format) -> Self {
        Self {
            format,
            has_header: true,
            null_text: String::new(),
            overrides_identity: false,
        }
    }

    // A value with one of these is quoted, and a quoted NULL text would read as that value
    pub fn check(&self) -> Result<()> {
        if self.format == Format::Csv && self.null_text.contains(['"', ',', '\r', '\n']) {
            bail!("The NULL text cannot hold a comma, a quote or a line break");
        }

        Ok(())
    }
}

pub struct Progress {
    stop: watch::Sender<bool>,
    rows: AtomicUsize,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            stop: watch::Sender::new(false),
            rows: AtomicUsize::new(0),
        }
    }
}

impl Progress {
    pub fn stop(&self) {
        self.stop.send_replace(true);
    }

    pub fn is_stopped(&self) -> bool {
        *self.stop.borrow()
    }

    pub fn rows(&self) -> usize {
        self.rows.load(Ordering::Relaxed)
    }
}

pub enum Source {
    Rows(Vec<Arc<Row>>),
    Table { session: Session, sql: String },
}

pub struct Export {
    pub options: Options,
    pub engine: Engine,
    // Where the SQL inserts to
    pub table: String,
    pub columns: Vec<Column>,
    // The columns to write, in their order
    pub order: Vec<usize>,
    pub source: Source,
}

impl Export {
    // Blocks the thread. Nothing is at the path until every row is written
    pub fn to_file(self, path: &Path, progress: &Progress, runtime: &Handle) -> Result<()> {
        let folder = path
            .parent()
            .context("the file has no folder")?
            .to_path_buf();
        let mut file = AtomicWriteFile::open(path)?;
        let mut out = BufWriter::new(&mut file);
        self.write(&mut out, &folder, progress, runtime)?;
        out.flush()?;
        drop(out);
        if progress.is_stopped() {
            bail!("stopped");
        }
        file.commit()?;

        Ok(())
    }

    pub fn to_text(self, progress: &Progress, runtime: &Handle) -> Result<String> {
        if self.options.format == Format::Xlsx {
            bail!("XLSX goes only to a file");
        }

        let mut out = Capped(Vec::new());
        let is_lines = self.options.format == Format::JsonLines;
        self.write(&mut out, Path::new(""), progress, runtime)?;
        if is_lines {
            out.0.pop();
        }

        Ok(String::from_utf8(out.0)?)
    }

    fn write(
        self,
        out: &mut (impl Write + Send),
        folder: &Path,
        progress: &Progress,
        runtime: &Handle,
    ) -> Result<()> {
        let Self {
            options,
            engine,
            table,
            columns,
            order,
            source,
        } = self;
        let columns_out: Vec<&Column> = order.iter().map(|place| &columns[*place]).collect();
        let out = Stoppable { out, progress };
        let mut writer = Writer::new(out, options, engine, &table, &columns_out, folder)?;
        let mut write = |row: &Row| -> Result<()> {
            if progress.is_stopped() {
                bail!("stopped");
            }
            let cells: Vec<&Cell> = order.iter().map(|place| &row[*place]).collect();
            writer.row(&cells)?;
            progress.rows.store(writer.rows, Ordering::Relaxed);
            Ok(())
        };

        match source {
            Source::Rows(rows) => rows.iter().try_for_each(|row| write(row))?,
            Source::Table { session, sql } => {
                runtime.block_on(read(session, sql, &columns, progress, &mut write))?;
            }
        }

        writer.finish()
    }
}

async fn read(
    session: Session,
    sql: String,
    columns: &[Column],
    progress: &Progress,
    write: &mut impl FnMut(&Row) -> Result<()>,
) -> Result<()> {
    let mut run = session.run_export(sql);
    let mut stop = progress.stop.subscribe();
    loop {
        let event = tokio::select! {
            event = run.next() => event,
            _ = stop.wait_for(|stop| *stop) => {
                run.cancel();
                // Closing the connection first would leave the query running on the server, and
                // the file of a stopped export must not wait for that server
                tokio::spawn(async move {
                    let end = async { while run.next().await.is_some() {} };
                    let _ = tokio::time::timeout(CANCEL_TIMEOUT, end).await;
                    drop(session);
                });
                bail!("stopped");
            }
        };
        match event {
            Some(Event::Columns(found)) => {
                if !found
                    .iter()
                    .map(|column| &column.name)
                    .eq(columns.iter().map(|column| &column.name))
                {
                    bail!("The columns of the table have changed. Reload it first");
                }
            }
            Some(Event::Rows(rows)) => rows.iter().try_for_each(&mut *write)?,
            Some(Event::LimitReached | Event::Messages(_)) => {}
            Some(Event::Finished(End::Complete { .. })) => return Ok(()),
            Some(Event::Finished(End::Failed(error))) => return Err(error.into()),
            Some(Event::Finished(End::Stopped | End::Cancelled | End::CarriedOut)) | None => {
                bail!("The server ended the query before its last row");
            }
        }
    }
}

struct Stoppable<'a, W> {
    out: &'a mut W,
    progress: &'a Progress,
}

impl<W: Write> Write for Stoppable<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.progress.is_stopped() {
            return Err(Error::other("stopped"));
        }
        self.out.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

struct Capped(Vec<u8>);

impl Write for Capped {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.0.len() + bytes.len() > MAX_COPY_MEGABYTES * 1024 * 1024 {
            return Err(Error::other(format!(
                "More than {MAX_COPY_MEGABYTES} MB do not go to the clipboard. Save a file instead"
            )));
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Writer<W> {
    out: W,
    options: Options,
    engine: Engine,
    // As the header shows them, and as JSON and SQL need them: each one once
    names: Vec<String>,
    // "insert into … values (", the same for every row
    insert: String,
    workbook: Workbook,
    keeps_zero: bool,
    rows: usize,
}

impl<W: Write + Send> Writer<W> {
    fn new(
        out: W,
        options: Options,
        engine: Engine,
        table: &str,
        columns: &[&Column],
        folder: &Path,
    ) -> Result<Self> {
        options.check()?;
        let names = match options.format {
            Format::Json | Format::JsonLines | Format::Sql => {
                // Two names that differ in case are one column for MySQL and SQLite
                let is_blind = options.format == Format::Sql && engine != Engine::Postgres;
                unique(columns.iter().map(|column| column.name.as_str()), is_blind)
            }
            Format::Csv | Format::Xlsx | Format::Markdown | Format::Tabs => {
                columns.iter().map(|column| column.name.clone()).collect()
            }
        };
        let quoted_names: Vec<String> = names.iter().map(|name| quoted(name, engine)).collect();
        let overriding = if options.overrides_identity {
            " overriding system value"
        } else {
            ""
        };
        let insert = format!(
            "insert into {} ({}){overriding} values (",
            quoted(table, engine),
            quoted_names.join(", ")
        );

        let mut writer = Self {
            out,
            options,
            engine,
            names,
            insert,
            workbook: Workbook::new(),
            keeps_zero: false,
            rows: 0,
        };
        writer.start(columns, folder)?;

        Ok(writer)
    }

    fn start(&mut self, columns: &[&Column], folder: &Path) -> Result<()> {
        match self.options.format {
            Format::Csv | Format::Tabs if self.options.has_header => {
                let separator = separator(self.options.format);
                let names = self.names.iter().map(|name| field(name, separator));
                line_of(&mut self.out, separator, names)?;
            }
            Format::Json => self.out.write_all(b"[")?,
            Format::Xlsx => {
                // The system's own folder can be in memory
                self.workbook.set_tempdir(folder)?;
                let sheet = self.workbook.add_worksheet_with_constant_memory()?;
                if self.options.has_header {
                    if self.names.iter().all(String::is_empty) {
                        keep_row(sheet, 0)?;
                    }
                    for (place, name) in self.names.iter().enumerate() {
                        write_text(sheet, 0, place, name)
                            .map_err(|error| sheet_error(error, "The header", name))?;
                    }
                }
            }
            Format::Markdown => {
                self.out.write_all(b"|")?;
                for name in &self.names {
                    self.out.write_all(b" ")?;
                    write_markdown(&mut self.out, name)?;
                    self.out.write_all(b" |")?;
                }
                let rules: Vec<&str> = columns
                    .iter()
                    .map(|column| {
                        if is_number(&column.type_name) {
                            "---:"
                        } else {
                            "---"
                        }
                    })
                    .collect();
                writeln!(self.out, "\n| {} |", rules.join(" | "))?;
            }
            Format::Csv | Format::Tabs | Format::JsonLines | Format::Sql => {}
        }

        Ok(())
    }

    fn row(&mut self, cells: &[&Cell]) -> Result<()> {
        let number = self.rows + 1;
        if let Some(place) = cells.iter().position(|cell| !is_whole(cell)) {
            bail!(
                "Row {}, column {}: only the beginning of the value was read",
                grouped(number),
                line(&self.names[place])
            );
        }

        match self.options.format {
            Format::Csv | Format::Tabs => {
                // One long value at a time in memory
                let fields = cells.iter().map(|cell| cell_field(&self.options, cell));
                line_of(&mut self.out, separator(self.options.format), fields)?;
            }
            Format::Json => {
                let before: &[u8] = if self.rows == 0 { b"\n" } else { b",\n" };
                self.out.write_all(before)?;
                write_json(&mut self.out, &self.names, cells)?;
            }
            Format::JsonLines => {
                write_json(&mut self.out, &self.names, cells)?;
                self.out.write_all(b"\n")?;
            }
            Format::Sql => {
                if self.engine == Engine::MySql
                    && !self.keeps_zero
                    && cells.iter().any(|cell| is_zero(cell))
                {
                    self.out.write_all(KEEP_ZERO)?;
                    self.keeps_zero = true;
                }
                self.out.write_all(self.insert.as_bytes())?;
                for (place, cell) in cells.iter().enumerate() {
                    if place > 0 {
                        self.out.write_all(b", ")?;
                    }
                    let value = literal(cell, self.engine).unwrap_or_else(|| "null".to_string());
                    self.out.write_all(value.as_bytes())?;
                }
                self.out.write_all(b");\n")?;
            }
            Format::Xlsx => self.sheet_row(cells)?,
            Format::Markdown => {
                self.out.write_all(b"|")?;
                for cell in cells {
                    self.out.write_all(b" ")?;
                    match cell {
                        Cell::Null => self.out.write_all(b"*NULL*")?,
                        cell => write_markdown(&mut self.out, &plain(cell))?,
                    }
                    self.out.write_all(b" |")?;
                }
                self.out.write_all(b"\n")?;
            }
        }
        self.rows = number;

        Ok(())
    }

    fn sheet_row(&mut self, cells: &[&Cell]) -> Result<()> {
        let row = self.rows + usize::from(self.options.has_header);
        if row >= MAX_SHEET_ROWS {
            bail!(
                "An XLSX sheet holds {} rows. Choose another format",
                grouped(MAX_SHEET_ROWS)
            );
        }

        let sheet = self.workbook.worksheet_from_index(0)?;
        if cells.iter().all(|cell| plain(cell).is_empty()) {
            keep_row(sheet, row)?;
        }
        for (place, cell) in cells.iter().enumerate() {
            let number = match cell {
                Cell::Null => continue,
                Cell::Number(text) => sheet_number(text),
                _ => None,
            };
            let written = match number {
                Some(number) => u16::try_from(place)
                    .map_err(|_| XlsxError::RowColumnLimitError)
                    .and_then(|place| sheet.write_number(row as u32, place, number).map(|_| ())),
                None => write_text(sheet, row, place, &plain(cell)),
            };
            written.map_err(|error| {
                let row = format!("Row {}", grouped(self.rows + 1));
                sheet_error(error, &row, &self.names[place])
            })?;
        }

        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        match self.options.format {
            Format::Json => {
                let after: &[u8] = if self.rows == 0 { b"]\n" } else { b"\n]\n" };
                self.out.write_all(after)?;
            }
            Format::Xlsx => self.workbook.save_to_writer(self.out)?,
            Format::Sql if self.keeps_zero => self.out.write_all(KEEP_ZERO_NO_MORE)?,
            Format::Csv | Format::Tabs | Format::JsonLines | Format::Sql | Format::Markdown => {}
        }

        Ok(())
    }
}

fn separator(format: Format) -> char {
    if format == Format::Tabs { '\t' } else { ',' }
}

fn line_of(
    out: &mut impl Write,
    separator: char,
    fields: impl ExactSizeIterator<Item = String>,
) -> Result<()> {
    let is_only = fields.len() == 1;
    for (place, field) in fields.enumerate() {
        if place > 0 {
            write!(out, "{separator}")?;
        }
        // A reader skips an empty line
        let is_line_empty = is_only && field.is_empty();
        out.write_all(if is_line_empty {
            b"\"\""
        } else {
            field.as_bytes()
        })?;
    }
    out.write_all(b"\n")?;

    Ok(())
}

fn cell_field(options: &Options, cell: &Cell) -> String {
    let separator = separator(options.format);
    if matches!(cell, Cell::Null) {
        return if options.format == Format::Tabs {
            String::new()
        } else {
            field(&options.null_text, separator)
        };
    }

    let value = plain(cell);
    // Quotes tell a value from a NULL that is written the same
    if options.format == Format::Csv && value == options.null_text {
        enclosed(&value)
    } else {
        field(&value, separator)
    }
}

fn field(text: &str, separator: char) -> String {
    if text.contains(['"', '\r', '\n', separator]) {
        enclosed(text)
    } else {
        text.to_string()
    }
}

// No cell is written for an empty text, nor for a blank without a format, and readers skip a row
// without cells
fn keep_row(sheet: &mut Worksheet, row: usize) -> Result<(), XlsxError> {
    let format = SheetFormat::new().set_num_format("@");

    sheet.write_blank(row as u32, 0, &format).map(|_| ())
}

// Never a formula, whatever sign the text starts with
fn write_text(
    sheet: &mut Worksheet,
    row: usize,
    place: usize,
    text: &str,
) -> Result<(), XlsxError> {
    let place = u16::try_from(place).map_err(|_| XlsxError::RowColumnLimitError)?;

    sheet.write_string(row as u32, place, text).map(|_| ())
}

fn sheet_error(error: XlsxError, row: &str, column: &str) -> anyhow::Error {
    let column = line(column);
    match error {
        XlsxError::MaxStringLengthExceeded => anyhow!(
            "{row}, column {column}: an XLSX cell holds 32,767 characters. Choose another format"
        ),
        XlsxError::RowColumnLimitError => {
            anyhow!("An XLSX sheet holds 16,384 columns. Choose another format")
        }
        error => error.into(),
    }
}

pub fn is_whole(cell: &Cell) -> bool {
    match cell {
        Cell::Null | Cell::Number(_) | Cell::Text(_) => true,
        Cell::Bytes { head, len, .. } => head.len() == *len,
        Cell::CutText { .. } => false,
    }
}

// A text is counted as the number it reads as
fn is_zero(cell: &Cell) -> bool {
    matches!(cell, Cell::Number(text) | Cell::Text(text) if text.trim().parse::<f64>() == Ok(0.0))
}

// Asked only of whole values
fn plain(cell: &Cell) -> Cow<'_, str> {
    match cell {
        Cell::Null => "".into(),
        Cell::Number(text) | Cell::Text(text) | Cell::CutText { head: text, .. } => text.into(),
        Cell::Bytes { head, .. } => hex::encode(head).into(),
    }
}

fn enclosed(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "\"\""))
}

fn write_markdown(out: &mut impl Write, text: &str) -> io::Result<()> {
    // A table drops the blanks at the edges of a cell
    let is_blank = |letter: char| letter.is_ascii_whitespace() && !matches!(letter, '\r' | '\n');
    let inner = text.trim_start_matches(is_blank);
    let start = text.len() - inner.len();
    let end = start + inner.trim_end_matches(is_blank).len();

    write_blanks(out, &text[..start])?;
    let mut rest = &text[start..end];
    while let Some(place) = rest.find([
        '\r', '\n', '\\', '|', '*', '_', '`', '~', '[', ']', '<', '&',
    ]) {
        out.write_all(&rest.as_bytes()[..place])?;
        let (special, after) = rest[place..].split_at(1);
        match special {
            // Beside the break it stays apart from a lone LF
            "\r" => out.write_all(b"&#13;")?,
            "\n" => out.write_all(b"<br>")?,
            special => write!(out, "\\{special}")?,
        }
        rest = after;
    }
    out.write_all(rest.as_bytes())?;

    write_blanks(out, &text[end..])
}

fn write_blanks(out: &mut impl Write, blanks: &str) -> io::Result<()> {
    blanks
        .bytes()
        .try_for_each(|blank| write!(out, "&#{blank};"))
}

// Two columns of a query can have one name
fn unique<'a>(names: impl Iterator<Item = &'a str>, is_blind: bool) -> Vec<String> {
    let mut taken = std::collections::HashSet::new();
    let key = |name: &str| {
        if is_blind {
            name.to_lowercase()
        } else {
            name.to_string()
        }
    };

    names
        .map(|name| {
            let mut free = name.to_string();
            let mut count = 1;
            while !taken.insert(key(&free)) {
                count += 1;
                free = format!("{name} ({count})");
            }
            free
        })
        .collect()
}

// The names are unique, and every cell is whole
fn write_json(out: &mut impl Write, names: &[String], cells: &[&Cell]) -> io::Result<()> {
    out.write_all(b"{")?;
    for (place, (name, cell)) in names.iter().zip(cells).enumerate() {
        if place > 0 {
            out.write_all(b",")?;
        }
        serde_json::to_writer(&mut *out, name)?;
        out.write_all(b":")?;
        match cell {
            Cell::Null => out.write_all(b"null")?,
            Cell::Number(number) if is_json_number(number) => out.write_all(number.as_bytes())?,
            Cell::Number(text) | Cell::Text(text) => serde_json::to_writer(&mut *out, text)?,
            cell => serde_json::to_writer(&mut *out, &plain(cell))?,
        }
    }

    out.write_all(b"}")
}

// A number a reader would round stays text
fn is_json_number(text: &str) -> bool {
    text.parse::<Number>().is_ok()
        && (text.parse::<i64>().is_ok() || text.parse::<u64>().is_ok() || exact(text).is_some())
}

fn sheet_number(text: &str) -> Option<f64> {
    let digits = text.trim_start_matches('-');
    let is_code =
        digits.starts_with('0') && digits[1..].starts_with(|next: char| next.is_ascii_digit());
    let whole = digits.split_once('.').map_or(digits, |(whole, _)| whole);
    let is_long = whole.len() > SHEET_DIGITS && whole.chars().all(|next| next.is_ascii_digit());
    if is_code || is_long {
        return None;
    }

    exact(text)
}

// None for a number that a double would change
fn exact(text: &str) -> Option<f64> {
    let number: f64 = text.parse().ok()?;
    let is_same = number.is_finite() && digits(text)? == digits(&format!("{number:e}"))?;

    is_same.then_some(number)
}

// The digits without the zeros around them, and the power of ten behind the last one
fn digits(number: &str) -> Option<(String, i64)> {
    let unsigned = number.trim_start_matches(['-', '+']);
    let (mantissa, power) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let (whole, part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let all = format!("{whole}{part}");
    if !all.chars().all(|digit| digit.is_ascii_digit()) {
        return None;
    }

    let kept = all.trim_end_matches('0');
    if kept.is_empty() {
        return Some((String::new(), 0));
    }
    let zeros = (all.len() - kept.len()) as i64;
    let power = power.parse::<i64>().ok()? - part.len() as i64 + zeros;

    Some((kept.trim_start_matches('0').to_string(), power))
}
