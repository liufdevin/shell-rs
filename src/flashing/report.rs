use std::{io::Write as _, path::Path};

use super::model::FlashRecord;

/// Kept only for the batch shown in the progress card, independently of
/// persistent history. Do not serialize the device instance or the full log.
#[derive(Clone, serde::Serialize)]
pub(super) struct BatchRow {
    #[serde(flatten)]
    pub record: FlashRecord,
    pub raw_path: Option<String>,
    pub boot_sha256: Option<String>,
    pub compatibility: Option<String>,
    pub storage: Option<String>,
    pub written_bytes: u64,
    pub failed_partition: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Copy)]
pub(super) enum Format {
    Csv,
    Json,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
        }
    }

    pub fn save(self, path: &Path, rows: &[BatchRow]) -> std::io::Result<()> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        match self {
            Self::Json => serde_json::to_writer_pretty(&mut file, rows)?,
            Self::Csv => file.write_all(csv(rows)?.as_bytes())?,
        }
        file.flush()?;
        file.persist(path).map_err(|e| e.error)?;
        Ok(())
    }
}

fn csv(rows: &[BatchRow]) -> serde_json::Result<String> {
    const COLUMNS: &[&str] = &[
        "batch_id",
        "device",
        "port",
        "outcome",
        "duration_ms",
        "finished_at",
        "mode",
        "verify",
        "firmware_path",
        "raw_path",
        "fingerprint",
        "boot_sha256",
        "compatibility",
        "storage",
        "written_bytes",
        "failed_partition",
        "error",
    ];
    let mut output = format!("\u{feff}{}\r\n", COLUMNS.join(","));
    for row in rows {
        let values = serde_json::to_value(row)?;
        for (ix, key) in COLUMNS.iter().enumerate() {
            if ix > 0 {
                output.push(',');
            }
            match &values[*key] {
                serde_json::Value::Null => {}
                serde_json::Value::String(value) => write_text(&mut output, value),
                value => output.push_str(&value.to_string()),
            }
        }
        output.push_str("\r\n");
    }
    Ok(output)
}

fn write_text(output: &mut String, value: &str) {
    output.push('"');
    // Quoting alone does not stop spreadsheet programs evaluating formulas.
    if value.trim_start().starts_with(['=', '+', '-', '@']) || value.starts_with(['\t', '\r', '\n'])
    {
        output.push('\'');
    }
    output.push_str(&value.replace('"', "\"\""));
    output.push('"');
}

#[test]
fn spreadsheet_text_escapes_formulas_quotes_and_line_breaks() {
    let mut value = String::new();
    write_text(&mut value, "  =1,量产\r\n\"A\"");
    assert_eq!(value, "\"'  =1,量产\r\n\"\"A\"\"\"");
}
