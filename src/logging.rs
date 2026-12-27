//! Log setup: env_logger, with one JSON object per line when the
//! `LOG_FORMAT=json` environment variable is set.

use log::Record;
use std::io::Write as _;

/// Install env_logger with `filter` as the filter string. Without
/// `LOG_FORMAT=json` the output is exactly env_logger's default.
pub fn init(filter: &str) {
    let mut builder = env_logger::Builder::new();
    builder.parse_filters(filter);
    if std::env::var("LOG_FORMAT").ok().as_deref() == Some("json") {
        builder.format(|buf, record| writeln!(buf, "{}", format_json(record)));
    }
    builder.init();
}

/// One JSON object for a record: "level", "msg", "target", then every
/// key-value pair of the record. A key that collides with one of the
/// first three gets an underscore behind it.
pub fn format_json(record: &Record) -> String {
    let mut out = String::new();
    out.push('{');
    let mut first = true;
    for (key, value) in [
        (
            "level",
            json_string(&record.level().as_str().to_lowercase()),
        ),
        ("msg", json_string(&record.args().to_string())),
        ("target", json_string(record.target())),
    ] {
        if !first {
            out.push(',');
        }
        first = false;
        out.push_str(&json_string(key));
        out.push(':');
        out.push_str(&value);
    }
    let _ = record.key_values().visit(&mut PairSink { out: &mut out });
    out.push('}');
    out
}

/// Quotes and escapes a string by hand: quote, backslash, and every
/// control character below 0x20.
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_finite_f64(n: f64) -> String {
    if n.is_finite() {
        format!("{n:?}")
    } else {
        // JSON has no NaN or Infinity.
        "null".to_owned()
    }
}

/// Appends one `"key":value` pair; the key gets an underscore behind it
/// when it collides with "level", "msg" or "target".
struct PairSink<'a> {
    out: &'a mut String,
}

impl<'kvs> log::kv::VisitSource<'kvs> for PairSink<'_> {
    fn visit_pair(
        &mut self,
        key: log::kv::Key<'kvs>,
        value: log::kv::Value<'kvs>,
    ) -> Result<(), log::kv::Error> {
        let mut rendered = String::new();
        value.visit(&mut ValueSink { out: &mut rendered })?;
        let key = key.as_str();
        let key = if matches!(key, "level" | "msg" | "target") {
            format!("{key}_")
        } else {
            key.to_owned()
        };
        self.out.push(',');
        self.out.push_str(&json_string(&key));
        self.out.push(':');
        self.out.push_str(&rendered);
        Ok(())
    }
}

/// Writes the value part of one pair.
struct ValueSink<'a> {
    out: &'a mut String,
}

macro_rules! sink_int {
    ($n:expr) => {{
        format!("{}", $n)
    }};
}

impl<'v> log::kv::VisitValue<'v> for ValueSink<'_> {
    fn visit_u64(&mut self, value: u64) -> Result<(), log::kv::Error> {
        self.out.push_str(&sink_int!(value));
        Ok(())
    }
    fn visit_i64(&mut self, value: i64) -> Result<(), log::kv::Error> {
        self.out.push_str(&sink_int!(value));
        Ok(())
    }
    fn visit_u128(&mut self, value: u128) -> Result<(), log::kv::Error> {
        self.out.push_str(&sink_int!(value));
        Ok(())
    }
    fn visit_i128(&mut self, value: i128) -> Result<(), log::kv::Error> {
        self.out.push_str(&sink_int!(value));
        Ok(())
    }
    fn visit_f64(&mut self, value: f64) -> Result<(), log::kv::Error> {
        self.out.push_str(&json_finite_f64(value));
        Ok(())
    }
    fn visit_bool(&mut self, value: bool) -> Result<(), log::kv::Error> {
        self.out.push_str(if value { "true" } else { "false" });
        Ok(())
    }
    fn visit_str(&mut self, value: &str) -> Result<(), log::kv::Error> {
        self.out.push_str(&json_string(value));
        Ok(())
    }
    fn visit_any(&mut self, value: log::kv::Value<'_>) -> Result<(), log::kv::Error> {
        // Smaller integers arrive here, not through visit_u64/visit_i64.
        if let Some(n) = value.to_u64() {
            self.out.push_str(&sink_int!(n));
            return Ok(());
        }
        if let Some(n) = value.to_i64() {
            self.out.push_str(&sink_int!(n));
            return Ok(());
        }
        match value.to_borrowed_str() {
            Some(s) => self.out.push_str(&json_string(s)),
            None => self.out.push_str(&json_string(&value.to_string())),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Level;

    #[test]
    fn escapes_quote_newline_backslash() {
        let rec = Record::builder()
            .args(format_args!("say \"hi\"\nnext \\ line"))
            .level(Level::Info)
            .target("holdup")
            .key_values(&None::<(log::kv::Key<'static>, log::kv::Value<'static>)>)
            .build();
        let expected = r#"{"level":"info","msg":"say \"hi\"\nnext \\ line","target":"holdup"}"#;
        assert_eq!(format_json(&rec), expected);
    }

    #[test]
    fn numbers_and_booleans_stay_native() {
        let kvs1: Vec<(log::kv::Key<'_>, log::kv::Value<'_>)> =
            vec![("duty_pct".into(), log::kv::Value::from(42u32))];
        let rec = Record::builder()
            .args(format_args!("x"))
            .level(Level::Warn)
            .target("t")
            .key_values(&kvs1)
            .build();
        assert_eq!(
            format_json(&rec),
            r#"{"level":"warn","msg":"x","target":"t","duty_pct":42}"#
        );
        let kvs2: Vec<(log::kv::Key<'_>, log::kv::Value<'_>)> = vec![
            ("duty_pct".into(), log::kv::Value::from(42u32)),
            ("load_pct".into(), log::kv::Value::from(17.5f64)),
            ("nut_up".into(), log::kv::Value::from(true)),
            ("nan".into(), log::kv::Value::from(f64::NAN)),
        ];
        let rec2 = Record::builder()
            .args(format_args!("x"))
            .level(Level::Warn)
            .target("t")
            .key_values(&kvs2)
            .build();
        let json = format_json(&rec2);
        assert!(json.contains(r#""duty_pct":42"#), "{json}");
        assert!(json.contains(r#""load_pct":17.5"#), "{json}");
        assert!(json.contains(r#""nut_up":true"#), "{json}");
        assert!(json.contains(r#""nan":null"#), "{json}");
    }

    #[test]
    fn msg_field_does_not_replace_message() {
        let kvs: Vec<(log::kv::Key<'_>, log::kv::Value<'_>)> =
            vec![("msg".into(), log::kv::Value::from("overwritten"))];
        let rec = Record::builder()
            .args(format_args!("real"))
            .level(Level::Info)
            .target("t")
            .key_values(&kvs)
            .build();
        let json = format_json(&rec);
        assert!(json.contains(r#""msg":"real""#), "{json}");
        assert!(json.contains(r#""msg_":"overwritten""#), "{json}");
    }
}
