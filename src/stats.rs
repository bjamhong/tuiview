//! Per-event records of the picture's path, for working out where time and bytes go.
//!
//! With `--stats FILE`, each stage writes one JSON object per event to FILE, one to a
//! line:
//!
//! - `agent_frame`: a picture from tuiview-agent. What macOS said changed (`rects`, as
//!   `[x, y, w, h]`), how long the frame waited for the encoder and took to encode on
//!   the Mac, its size, and how long decoding took here.
//! - `update`: a rectangle applied to the held picture, and the part of it that
//!   actually differed (`damage`, absent when nothing did).
//! - `draw`: a frame composed for the terminal: tiles, bytes, and how long composing
//!   took; `dropped` when the terminal was still busy with the last one.
//! - `write`: the terminal taking a frame, and how long it took to.
//!
//! Every record also has `t`, seconds since the Unix epoch, and `kind`. Recording is
//! off unless asked for, and then costs each stage one check of a static.

use std::fs::{File, OpenOptions};
use std::io::{LineWriter, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

static SINK: OnceLock<Mutex<LineWriter<File>>> = OnceLock::new();

/// Start writing records to `path`, which only this user can read: the rectangles
/// say where things change on someone's screen.
pub fn open(path: &Path) -> std::io::Result<()> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)?;
    let _ = SINK.set(Mutex::new(LineWriter::new(file)));
    Ok(())
}

/// Whether records are being kept, for a stage to skip work that only feeds them.
pub fn enabled() -> bool {
    SINK.get().is_some()
}

/// Write one record; `fields` is a JSON object.
pub fn record(kind: &str, fields: Value) {
    let Some(sink) = SINK.get() else {
        return;
    };
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let line = line(kind, fields, t);
    if let Ok(mut out) = sink.lock() {
        let _ = out.write_all(line.as_bytes());
    }
}

/// Microseconds, as recorded.
pub fn micros(d: std::time::Duration) -> u64 {
    d.as_micros().min(u128::from(u64::MAX)) as u64
}

fn line(kind: &str, fields: Value, t: f64) -> String {
    let mut object = match fields {
        Value::Object(object) => object,
        _ => Map::new(),
    };
    // To the microsecond, which is as fine as anything here is measured.
    object.insert("t".into(), ((t * 1e6).round() / 1e6).into());
    object.insert("kind".into(), kind.into());
    let mut line = Value::Object(object).to_string();
    line.push('\n');
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_record_is_one_line_of_json_with_its_time_and_kind() {
        let text = line("draw", json!({"tiles": 3}), 1_700_000_000.123_456_7);
        assert!(text.ends_with('\n'));
        assert_eq!(text.matches('\n').count(), 1);
        let back: Value = serde_json::from_str(text.trim_end()).unwrap();
        assert_eq!(back["kind"], "draw");
        assert_eq!(back["tiles"], 3);
        assert_eq!(back["t"], 1_700_000_000.123_457);
    }
}
