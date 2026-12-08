//! Plain Unified Namespace topics: the tag is the topic, the payload is JSON.

use serde_json::Value;
use vajradb_connect::Reading;

/// The reading in a plain topic's `payload`, received at `now` (milliseconds since the Unix
/// epoch). The tag is the topic. Accepted payloads, as JSON:
///
/// - a number, or `true`/`false` (stored as 1 and 0), taken at `now` with Good quality;
/// - an object with `value` (a number or `true`/`false`), and optionally `timestamp` (or
///   `timestamp_ms`, as United Manufacturing Hub writes it), whole milliseconds since the
///   epoch, and `quality`, an OPC UA status code; other fields are ignored.
///
/// Anything else, a value that is not finite included, is `None`.
pub fn reading(topic: &str, payload: &[u8], now: i64) -> Option<Reading> {
    let json: Value = serde_json::from_slice(payload).ok()?;
    let (value, t, q) = match &json {
        Value::Object(o) => {
            let t = match o.get("timestamp").or_else(|| o.get("timestamp_ms")) {
                Some(t) => t.as_i64()?,
                None => now,
            };
            let q = match o.get("quality") {
                Some(q) => u32::try_from(q.as_u64()?).ok()?,
                None => 0,
            };
            (o.get("value")?, t, q)
        }
        v => (v, now, 0),
    };
    let v = match value {
        Value::Bool(b) => f64::from(u8::from(*b)),
        v => v.as_f64().filter(|v| v.is_finite())?,
    };
    Some(Reading {
        tag: topic.to_string(),
        t,
        v,
        q,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(payload: &str) -> Option<(i64, f64, u32)> {
        reading("plant/area1/TI-101", payload.as_bytes(), 7).map(|r| {
            assert_eq!(r.tag, "plant/area1/TI-101");
            (r.t, r.v, r.q)
        })
    }

    #[test]
    fn accepted_payloads() {
        assert_eq!(read("21.5"), Some((7, 21.5, 0)));
        assert_eq!(read(" -3 "), Some((7, -3.0, 0)));
        assert_eq!(read("true"), Some((7, 1.0, 0)));
        assert_eq!(read(r#"{"value": false}"#), Some((7, 0.0, 0)));
        assert_eq!(
            read(r#"{"value": 1.5, "timestamp": 1700000000000, "quality": 1073741824}"#),
            Some((1_700_000_000_000, 1.5, 0x4000_0000))
        );
        assert_eq!(
            read(r#"{"timestamp_ms": 5, "value": 2, "unit": "degC"}"#),
            Some((5, 2.0, 0))
        );
    }

    #[test]
    fn rejected_payloads() {
        for p in [
            "",
            "abc",
            r#""21.5""#,
            "null",
            "[1]",
            "1e999",
            r#"{"v": 1}"#,
            r#"{"value": "1"}"#,
            r#"{"value": 1, "timestamp": 1.5}"#,
            r#"{"value": 1, "timestamp": "2024-01-01T00:00:00Z"}"#,
            r#"{"value": 1, "quality": -1}"#,
            r#"{"value": 1, "quality": 4294967296}"#,
        ] {
            assert_eq!(read(p), None, "{p}");
        }
    }
}
