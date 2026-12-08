//! The parts of the `vajradb-opcua` connector that need no connection: reading the node list
//! ([`nodes`]), turning an OPC UA data value into a reading ([`reading`]), and what browsing
//! keeps and suggests ([`maybe_number`], [`tag_for`]). Times are milliseconds since the Unix
//! epoch. The binary (`src/main.rs`) subscribes, buffers and sends.

use std::collections::HashSet;

use opcua::types::{DataValue, NodeId, Variant};
use vajradb_connect::Reading;

/// The node list: one node per line, its node id and its tag separated by a tab, such as
/// `ns=2;s=Boiler1.Temperature<TAB>plant/boiler1/TI-101`. Blank lines and lines starting with
/// `#` are skipped; spaces around either field are trimmed. Node ids are in the OPC UA text form
/// (`ns=2;s=Name`, `ns=2;i=1001`, `i=2258`, ...).
///
/// Errors, naming the line, on a line without a tab, a node id that does not parse, an empty
/// tag, or a node or tag that appears twice; and on a list with no node.
pub fn nodes(text: &str) -> Result<Vec<(NodeId, String)>, String> {
    let mut out = vec![];
    let (mut seen_nodes, mut seen_tags) = (HashSet::new(), HashSet::new());
    for (i, line) in text.lines().enumerate() {
        let at = |m: &str| format!("line {}: {m}", i + 1);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let (node, tag) = line
            .split_once('\t')
            .ok_or_else(|| at("expected a node id, a tab and a tag"))?;
        let (node, tag) = (node.trim(), tag.trim());
        let id: NodeId = node
            .parse()
            .map_err(|_| at(&format!("{node:?} is not a node id")))?;
        if tag.is_empty() {
            return Err(at("the tag is empty"));
        }
        if !seen_nodes.insert(id.clone()) {
            return Err(at(&format!("node {node} is listed twice")));
        }
        if !seen_tags.insert(tag.to_string()) {
            return Err(at(&format!("tag {tag:?} is listed twice")));
        }
        out.push((id, tag.to_string()));
    }
    if out.is_empty() {
        return Err("the node list has no nodes".into());
    }
    Ok(out)
}

/// The reading of `tag` in a data value received at `now` (milliseconds since the Unix epoch):
///
/// - the time is the source timestamp, else the server timestamp, else `now`;
/// - the quality is the value's status code, unchanged (OPC UA status codes are VajraDB's
///   quality codes); a missing status is Good;
/// - a Bad value (status `0x80000000` and up) has no value: it is stored as 0 whatever the
///   server sent;
/// - otherwise the value is a Boolean (1 or 0) or a number of any OPC UA numeric type.
///
/// `None` for a value that is not Bad and is not a finite number or a Boolean (a string, an
/// array, an empty value, NaN): the connector skips it.
pub fn reading(tag: &str, dv: &DataValue, now: i64) -> Option<Reading> {
    let q = dv.status.map_or(0, |s| s.bits());
    let time = [dv.source_timestamp, dv.server_timestamp]
        .into_iter()
        .flatten()
        .find(|t| !t.is_null());
    let t = time.map_or(now, |t| t.as_chrono().timestamp_millis());
    let v = if q & 0x8000_0000 != 0 {
        0.0
    } else {
        number(dv.value.as_ref()?).filter(|v| v.is_finite())?
    };
    Some(Reading {
        tag: tag.to_string(),
        t,
        v,
        q,
    })
}

/// A scalar Boolean or number as `f64`. 64-bit integers beyond 2^53 are rounded.
fn number(v: &Variant) -> Option<f64> {
    Some(match *v {
        Variant::Boolean(b) => f64::from(u8::from(b)),
        Variant::SByte(n) => n.into(),
        Variant::Byte(n) => n.into(),
        Variant::Int16(n) => n.into(),
        Variant::UInt16(n) => n.into(),
        Variant::Int32(n) => n.into(),
        Variant::UInt32(n) => n.into(),
        Variant::Int64(n) => n as f64,
        Variant::UInt64(n) => n as f64,
        Variant::Float(n) => n.into(),
        Variant::Double(n) => n,
        _ => return None,
    })
}

/// Whether a variable of data type `t` may hold a number or a Boolean: `false` only for the
/// standard (namespace 0) types that cannot, such as String, DateTime or a structure. The
/// numeric types, Enumeration, the abstract Number, Integer and UInteger, Duration and
/// BaseDataType (any value) are `true`, and so is every type of another namespace, which may be
/// an enumeration or a subtype of a number: the connector skips its values at run time if not.
pub fn maybe_number(t: &NodeId) -> bool {
    use opcua::types::Identifier;
    // Boolean 1, SByte to Double 2-11, BaseDataType 24, Number 26, Integer 27, UInteger 28,
    // Enumeration 29, Duration 290.
    t.namespace != 0
        || matches!(
            t.identifier,
            Identifier::Numeric(1..=11 | 24 | 26..=29 | 290)
        )
}

/// The tag suggested for a node at browse path `path` (browse names from below the root): the
/// names joined by `/`, with tabs, line breaks and other control characters, which a node list
/// cannot hold, as `_`.
pub fn tag_for(path: &[String]) -> String {
    path.join("/")
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::types::{DateTime, StatusCode};

    #[test]
    fn browsed_types_and_tags() {
        for (t, want) in [
            (1u32, true), // Boolean
            (11, true),   // Double
            (29, true),   // Enumeration
            (290, true),  // Duration
            (24, true),   // BaseDataType
            (12, false),  // String
            (13, false),  // DateTime
            (884, false), // Range
        ] {
            assert_eq!(maybe_number(&NodeId::new(0, t)), want, "i={t}");
        }
        assert!(maybe_number(&NodeId::new(2, 3000u32)));
        assert!(maybe_number(&NodeId::new(2, "MyEnum")));
        let path = ["Plant".to_string(), "Boiler 1".into(), "T\tI\n".into()];
        assert_eq!(tag_for(&path), "Plant/Boiler 1/T_I_");
        // A suggested tag is a valid one in a node list.
        let list = format!("ns=2;s=x\t{}\n", tag_for(&path));
        assert_eq!(nodes(&list).unwrap()[0].1, "Plant/Boiler 1/T_I_");
    }

    #[test]
    fn node_lists() {
        let list = "# node\ttag\n\nns=2;s=Boiler1.Temp\tplant/TI-101\n i=2258 \t clock \n";
        assert_eq!(
            nodes(list).unwrap(),
            [
                (NodeId::new(2, "Boiler1.Temp"), "plant/TI-101".into()),
                (NodeId::new(0, 2258u32), "clock".into()),
            ]
        );
        for (bad, error) in [
            ("ns=2;s=A plant/TI-101", "line 1: expected"),
            ("x=1\ta", "line 1: \"x=1\" is not a node id"),
            ("\n# c\nns=2;i=1\t ", "line 3: the tag is empty"),
            (
                "ns=2;i=1\ta\nns=2;i=1\tb",
                "line 2: node ns=2;i=1 is listed twice",
            ),
            (
                "ns=2;i=1\ta\nns=2;i=2\ta",
                "line 2: tag \"a\" is listed twice",
            ),
            ("# nothing\n", "the node list has no nodes"),
        ] {
            let e = nodes(bad).unwrap_err();
            assert!(e.starts_with(error), "{bad:?}: {e}");
        }
    }

    fn dv(value: Option<Variant>, status: Option<StatusCode>) -> DataValue {
        DataValue {
            value,
            status,
            ..Default::default()
        }
    }

    fn read(dv: &DataValue) -> Option<(i64, f64, u32)> {
        reading("a", dv, 7).map(|r| {
            assert_eq!(r.tag, "a");
            (r.t, r.v, r.q)
        })
    }

    #[test]
    fn values() {
        for (v, want) in [
            (Variant::Boolean(true), 1.0),
            (Variant::Boolean(false), 0.0),
            (Variant::SByte(-3), -3.0),
            (Variant::Byte(200), 200.0),
            (Variant::Int16(-300), -300.0),
            (Variant::UInt16(60000), 60000.0),
            (Variant::Int32(-70000), -70000.0),
            (Variant::UInt32(4_000_000_000), 4e9),
            (Variant::Int64(-(1 << 40)), -(2f64.powi(40))),
            (Variant::UInt64(1 << 50), 2f64.powi(50)),
            (Variant::Float(1.5), 1.5),
            (Variant::Double(21.25), 21.25),
        ] {
            assert_eq!(
                read(&dv(Some(v.clone()), None)),
                Some((7, want, 0)),
                "{v:?}"
            );
        }
        for v in [
            None,
            Some(Variant::Empty),
            Some(Variant::from("21.5")),
            Some(Variant::Double(f64::NAN)),
            Some(Variant::Float(f32::INFINITY)),
            Some(Variant::from(vec![1.0f64, 2.0])),
        ] {
            assert_eq!(read(&dv(v.clone(), None)), None, "{v:?}");
            // Not Bad: an Uncertain value needs a value too.
            let uncertain = Some(StatusCode::UncertainLastUsableValue);
            assert_eq!(read(&dv(v.clone(), uncertain)), None, "{v:?}");
        }
    }

    #[test]
    fn qualities_pass_through_and_bad_has_no_value() {
        let uncertain = StatusCode::UncertainSensorNotAccurate;
        let got = read(&dv(Some(Variant::Double(2.5)), Some(uncertain)));
        assert_eq!(got, Some((7, 2.5, uncertain.bits())));
        // Good with info bits (here a value overflow) is kept as sent.
        let good = StatusCode::Good.set_overflow(true);
        let got = read(&dv(Some(Variant::Int32(4)), Some(good)));
        assert_eq!(got, Some((7, 4.0, good.bits())));
        let bad = StatusCode::BadSensorFailure;
        for v in [None, Some(Variant::Double(99.0)), Some(Variant::from("x"))] {
            assert_eq!(read(&dv(v, Some(bad))), Some((7, 0.0, bad.bits())));
        }
    }

    #[test]
    fn source_time_then_server_time_then_now() {
        let source = DateTime::ymd_hms(2023, 11, 14, 22, 13, 20); // 1_700_000_000_000 ms
        let server = DateTime::ymd_hms(2023, 11, 14, 22, 13, 21);
        let mut d = dv(Some(Variant::Double(1.0)), None);
        d.source_timestamp = Some(source);
        d.server_timestamp = Some(server);
        assert_eq!(read(&d).unwrap().0, 1_700_000_000_000);
        d.source_timestamp = None;
        assert_eq!(read(&d).unwrap().0, 1_700_000_001_000);
        d.server_timestamp = Some(DateTime::null());
        assert_eq!(read(&d).unwrap().0, 7);
    }
}
