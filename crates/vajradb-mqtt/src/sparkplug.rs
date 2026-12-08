//! Sparkplug B: topics `spBv1.0/GROUP/KIND/NODE[/DEVICE]` with protobuf payloads. A metric's
//! tag is `GROUP/NODE/DEVICE/METRIC`, or `GROUP/NODE/METRIC` for the node's own metrics.
//!
//! The message types are the parts of the published schema (Eclipse Tahu's
//! `sparkplug_b.proto`, Sparkplug 3.0) that carry readings, with the same field numbers;
//! fields not listed here are skipped when decoding.

use std::collections::HashMap;

use vajradb_connect::Reading;

/// A Sparkplug B payload.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Payload {
    /// Milliseconds since the Unix epoch.
    #[prost(uint64, optional, tag = "1")]
    pub timestamp: Option<u64>,
    #[prost(message, repeated, tag = "2")]
    pub metrics: Vec<Metric>,
    #[prost(uint64, optional, tag = "3")]
    pub seq: Option<u64>,
}

/// A metric: named in birth messages, and by name or by the alias its birth gave it after.
#[derive(Clone, PartialEq, prost::Message)]
pub struct Metric {
    #[prost(string, optional, tag = "1")]
    pub name: Option<String>,
    #[prost(uint64, optional, tag = "2")]
    pub alias: Option<u64>,
    /// Milliseconds since the Unix epoch.
    #[prost(uint64, optional, tag = "3")]
    pub timestamp: Option<u64>,
    /// One of the `datatype` constants.
    #[prost(uint32, optional, tag = "4")]
    pub datatype: Option<u32>,
    #[prost(bool, optional, tag = "7")]
    pub is_null: Option<bool>,
    #[prost(message, optional, tag = "9")]
    pub properties: Option<PropertySet>,
    #[prost(oneof = "Value", tags = "10, 11, 12, 13, 14, 15")]
    pub value: Option<Value>,
}

/// A metric's value. Signed integers are sent as their two's complement bits.
#[derive(Clone, PartialEq, prost::Oneof)]
pub enum Value {
    #[prost(uint32, tag = "10")]
    Int(u32),
    #[prost(uint64, tag = "11")]
    Long(u64),
    #[prost(float, tag = "12")]
    Float(f32),
    #[prost(double, tag = "13")]
    Double(f64),
    #[prost(bool, tag = "14")]
    Boolean(bool),
    #[prost(string, tag = "15")]
    String(String),
}

/// A metric's properties, such as `Quality`: `keys[i]` names `values[i]`.
#[derive(Clone, PartialEq, prost::Message)]
pub struct PropertySet {
    #[prost(string, repeated, tag = "1")]
    pub keys: Vec<String>,
    #[prost(message, repeated, tag = "2")]
    pub values: Vec<PropertyValue>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PropertyValue {
    #[prost(uint32, optional, tag = "1")]
    pub r#type: Option<u32>,
    #[prost(oneof = "PropertyNumber", tags = "3, 4")]
    pub value: Option<PropertyNumber>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum PropertyNumber {
    #[prost(uint32, tag = "3")]
    Int(u32),
    #[prost(uint64, tag = "4")]
    Long(u64),
}

/// Sparkplug B data types (the ones with numeric values).
pub mod datatype {
    pub const INT8: u32 = 1;
    pub const INT16: u32 = 2;
    pub const INT32: u32 = 3;
    pub const INT64: u32 = 4;
    pub const UINT8: u32 = 5;
    pub const UINT16: u32 = 6;
    pub const UINT32: u32 = 7;
    pub const UINT64: u32 = 8;
    pub const FLOAT: u32 = 9;
    pub const DOUBLE: u32 = 10;
    pub const BOOLEAN: u32 = 11;
    pub const DATETIME: u32 = 13;
}

/// The OPC UA code stored for the metrics of a node or device that went offline.
pub const OFFLINE: u32 = 0x8000_0000;

/// What a message gave: its readings, and how many metrics it had that could not be read
/// (not numeric, an unknown alias, or an undecodable payload).
#[derive(Debug, Default, PartialEq)]
pub struct Decoded {
    pub readings: Vec<Reading>,
    pub unreadable: usize,
}

/// What a birth told about one node or device, until its death or next birth.
#[derive(Default)]
struct Session {
    aliases: HashMap<u64, String>,
    /// Every metric seen, with its data type if known.
    metrics: HashMap<String, Option<u32>>,
    bd_seq: Option<u64>,
}

/// Decodes Sparkplug B messages, keeping the aliases and data types that births give.
#[derive(Default)]
pub struct Decoder {
    /// By tag prefix: `GROUP/NODE` or `GROUP/NODE/DEVICE`.
    sessions: HashMap<String, Session>,
}

impl Decoder {
    /// Whether `topic` is a Sparkplug B topic.
    pub fn handles(topic: &str) -> bool {
        topic.starts_with("spBv1.0/")
    }

    /// The readings in a message received at `now` (milliseconds since the Unix epoch).
    ///
    /// - Births and data give one reading per numeric metric, at the metric's timestamp, else
    ///   the payload's, else `now`. Booleans are 1 and 0. A null metric is Bad.
    /// - Quality comes from a metric's `Quality` property, an OPC DA code (see
    ///   [`opc_da_quality`]); without one, Good.
    /// - A node's death (with the `bdSeq` of its last birth, or none) and a device's death
    ///   give an [`OFFLINE`] reading at `now`, value 0, for each metric the node or device
    ///   had, and forget its aliases.
    /// - Commands, host `STATE` messages and unknown topics give nothing.
    pub fn decode(&mut self, topic: &str, payload: &[u8], now: i64) -> Decoded {
        let parts: Vec<&str> = topic.split('/').collect();
        let (kind, prefix) = match parts[..] {
            [_, group, kind, node] => (kind, format!("{group}/{node}")),
            [_, group, kind, node, device] => (kind, format!("{group}/{node}/{device}")),
            _ => return Decoded::default(),
        };
        if !["NBIRTH", "DBIRTH", "NDATA", "DDATA", "NDEATH", "DDEATH"].contains(&kind) {
            return Decoded::default();
        }
        let Ok(p) = <Payload as prost::Message>::decode(payload) else {
            return Decoded {
                readings: vec![],
                unreadable: 1,
            };
        };
        let time = |t: Option<u64>| t.or(p.timestamp).map_or(now, |t| t as i64);
        let mut out = Decoded::default();
        let mine = |key: &str| key == prefix || key.starts_with(&format!("{prefix}/"));
        match kind {
            "NDEATH" | "DDEATH" => {
                let bd_seq = p.metrics.iter().find_map(bd_seq);
                if let (Some(birth), Some(death)) =
                    (self.sessions.get(&prefix).and_then(|s| s.bd_seq), bd_seq)
                    && birth != death
                {
                    return out; // The will of an earlier connection.
                }
                // A death is usually the node's MQTT will, written when it connected, so its
                // timestamp is the connection's: the outage is when it arrives.
                let t = now;
                let mut gone: Vec<String> = if kind == "NDEATH" {
                    self.sessions.keys().filter(|k| mine(k)).cloned().collect()
                } else {
                    vec![prefix]
                };
                gone.sort();
                for key in gone {
                    let Some(session) = self.sessions.remove(&key) else {
                        continue;
                    };
                    let mut names: Vec<_> = session.metrics.into_keys().collect();
                    names.sort();
                    out.readings.extend(names.into_iter().map(|name| Reading {
                        tag: format!("{key}/{name}"),
                        t,
                        v: 0.0,
                        q: OFFLINE,
                    }));
                }
            }
            _ => {
                let birth = kind.ends_with("BIRTH");
                if kind == "NBIRTH" {
                    self.sessions.retain(|k, _| !mine(k));
                }
                if birth {
                    let session = Session {
                        bd_seq: p.metrics.iter().find_map(bd_seq),
                        ..Session::default()
                    };
                    self.sessions.insert(prefix.clone(), session);
                }
                let session = self.sessions.entry(prefix.clone()).or_default();
                for m in &p.metrics {
                    let name = match (&m.name, m.alias) {
                        (Some(name), alias) => {
                            if let (true, Some(alias)) = (birth, alias) {
                                session.aliases.insert(alias, name.clone());
                            }
                            name.clone()
                        }
                        (None, Some(alias)) => match session.aliases.get(&alias) {
                            Some(name) => name.clone(),
                            None => {
                                out.unreadable += 1;
                                continue;
                            }
                        },
                        (None, None) => {
                            out.unreadable += 1;
                            continue;
                        }
                    };
                    let known = session.metrics.entry(name.clone()).or_default();
                    *known = m.datatype.or(*known);
                    let datatype = *known;
                    let (v, q) = if m.is_null == Some(true) {
                        (0.0, OFFLINE)
                    } else if let Some(v) = m.value.as_ref().and_then(|v| number(datatype, v)) {
                        (v, quality(m.properties.as_ref()))
                    } else {
                        out.unreadable += 1;
                        continue;
                    };
                    out.readings.push(Reading {
                        tag: format!("{prefix}/{name}"),
                        t: time(m.timestamp),
                        v,
                        q,
                    });
                }
            }
        }
        out
    }
}

/// A `bdSeq` metric's value.
fn bd_seq(m: &Metric) -> Option<u64> {
    match (m.name.as_deref(), &m.value) {
        (Some("bdSeq"), Some(Value::Long(n))) => Some(*n),
        (Some("bdSeq"), Some(Value::Int(n))) => Some(u64::from(*n)),
        _ => None,
    }
}

/// A numeric value, read by its data type: signed types from their two's complement bits,
/// and integers without a known data type as signed. `None` if not numeric or not finite.
fn number(datatype: Option<u32>, value: &Value) -> Option<f64> {
    use datatype::*;
    let v = match (datatype, value) {
        (Some(INT8), Value::Int(i)) => f64::from(*i as u8 as i8),
        (Some(INT16), Value::Int(i)) => f64::from(*i as u16 as i16),
        (Some(UINT8 | UINT16 | UINT32), Value::Int(i)) => f64::from(*i),
        (_, Value::Int(i)) => f64::from(*i as i32),
        // ponytail: 64-bit integers beyond 2^53 lose their low bits as f64, as the server
        // stores f64.
        (Some(UINT64 | DATETIME), Value::Long(l)) => *l as f64,
        (_, Value::Long(l)) => *l as i64 as f64,
        (_, Value::Float(f)) => f64::from(*f),
        (_, Value::Double(d)) => *d,
        (_, Value::Boolean(b)) => f64::from(u8::from(*b)),
        (_, Value::String(_)) => return None,
    };
    v.is_finite().then_some(v)
}

/// The OPC UA code for a metric's `Quality` property; Good without one.
fn quality(properties: Option<&PropertySet>) -> u32 {
    let Some(p) = properties else { return 0 };
    let code = p
        .keys
        .iter()
        .zip(&p.values)
        .find(|(k, _)| k.as_str() == "Quality")
        .and_then(|(_, v)| match v.value {
            Some(PropertyNumber::Int(n)) => Some(u64::from(n)),
            Some(PropertyNumber::Long(n)) => Some(n),
            None => None,
        });
    code.map_or(0, opc_da_quality)
}

/// Maps an OPC DA quality code, as Sparkplug B uses (192 is Good), onto an OPC UA status
/// code by its quality bits (7 and 6): Good (192 to 255) is `0`, Uncertain (64 to 127) is
/// `0x40000000`, and Bad (0 to 63), the unused 128 to 191 and anything above 255 are
/// `0x80000000`. The sub-status bits are not carried over.
pub fn opc_da_quality(code: u64) -> u32 {
    match code {
        192..=255 => 0,
        64..=127 => 0x4000_0000,
        _ => 0x8000_0000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;

    fn metric(name: Option<&str>, alias: Option<u64>, datatype: u32, value: Value) -> Metric {
        Metric {
            name: name.map(String::from),
            alias,
            timestamp: None,
            datatype: Some(datatype),
            is_null: None,
            properties: None,
            value: Some(value),
        }
    }

    fn payload(timestamp: Option<u64>, metrics: Vec<Metric>) -> Vec<u8> {
        Payload {
            timestamp,
            metrics,
            seq: Some(0),
        }
        .encode_to_vec()
    }

    fn values(d: &Decoded) -> Vec<(&str, i64, f64, u32)> {
        d.readings
            .iter()
            .map(|r| (r.tag.as_str(), r.t, r.v, r.q))
            .collect()
    }

    #[test]
    fn data_types() {
        use datatype::*;
        let cases = [
            (INT8, Value::Int(0xFF), -1.0),
            (INT8, Value::Int(0xFFFF_FF80), -128.0),
            (INT16, Value::Int(0x8000), -32768.0),
            (INT32, Value::Int(u32::MAX), -1.0),
            (INT64, Value::Long(u64::MAX - 4), -5.0),
            (UINT8, Value::Int(200), 200.0),
            (UINT32, Value::Int(u32::MAX), 4294967295.0),
            (UINT64, Value::Long(1 << 40), (1u64 << 40) as f64),
            (FLOAT, Value::Float(1.5), 1.5),
            (DOUBLE, Value::Double(-2.25), -2.25),
            (BOOLEAN, Value::Boolean(true), 1.0),
        ];
        for (datatype, value, want) in cases {
            assert_eq!(number(Some(datatype), &value), Some(want), "{datatype}");
        }
        assert_eq!(number(None, &Value::Int(u32::MAX)), Some(-1.0));
        assert_eq!(number(Some(12), &Value::String("x".into())), None);
        assert_eq!(number(Some(FLOAT), &Value::Float(f32::NAN)), None);
    }

    #[test]
    fn opc_da_qualities() {
        assert_eq!(opc_da_quality(192), 0);
        assert_eq!(opc_da_quality(216), 0); // Good, local override
        assert_eq!(opc_da_quality(64), 0x4000_0000);
        assert_eq!(opc_da_quality(0), 0x8000_0000);
        assert_eq!(opc_da_quality(24), 0x8000_0000); // Bad, communication failure
        assert_eq!(opc_da_quality(128), 0x8000_0000);
        assert_eq!(opc_da_quality(500), 0x8000_0000);
    }

    #[test]
    fn births_data_and_deaths() {
        use datatype::*;
        let mut d = Decoder::default();
        let bd = |n| metric(Some("bdSeq"), None, INT64, Value::Long(n));
        let mut temp = metric(Some("Temperature"), Some(2), DOUBLE, Value::Double(20.5));
        temp.timestamp = Some(900);
        temp.properties = Some(PropertySet {
            keys: vec!["Quality".into()],
            values: vec![PropertyValue {
                r#type: Some(3),
                value: Some(PropertyNumber::Int(64)),
            }],
        });
        let nbirth = payload(
            Some(1000),
            vec![
                bd(3),
                metric(Some("Uptime"), Some(1), INT32, Value::Int(5)),
                metric(Some("Label"), Some(9), 12, Value::String("x".into())),
            ],
        );
        let got = d.decode("spBv1.0/g/NBIRTH/n", &nbirth, 1);
        assert_eq!(
            values(&got),
            [("g/n/bdSeq", 1000, 3.0, 0), ("g/n/Uptime", 1000, 5.0, 0)]
        );
        assert_eq!(got.unreadable, 1);
        let got = d.decode("spBv1.0/g/DBIRTH/n/plc", &payload(None, vec![temp]), 7);
        assert_eq!(
            values(&got),
            [("g/n/plc/Temperature", 900, 20.5, 0x4000_0000)]
        );

        // By alias, without the data type: Int32 from the birth reads -1 as signed.
        let mut uptime = metric(None, Some(1), 0, Value::Int(u32::MAX));
        uptime.datatype = None;
        let mut null = metric(None, Some(2), DOUBLE, Value::Double(0.0));
        null.is_null = Some(true);
        let ndata = payload(
            Some(2000),
            vec![uptime, metric(None, Some(77), INT32, Value::Int(1))],
        );
        let got = d.decode("spBv1.0/g/NDATA/n", &ndata, 1);
        assert_eq!(values(&got), [("g/n/Uptime", 2000, -1.0, 0)]);
        assert_eq!(got.unreadable, 1, "alias 77 is unknown");
        let got = d.decode("spBv1.0/g/DDATA/n/plc", &payload(Some(2001), vec![null]), 1);
        assert_eq!(values(&got), [("g/n/plc/Temperature", 2001, 0.0, OFFLINE)]);

        // The will of an earlier connection is ignored; the current one's marks all offline.
        let got = d.decode("spBv1.0/g/NDEATH/n", &payload(None, vec![bd(2)]), 3000);
        assert_eq!(got, Decoded::default());
        // A will carries the time it was written, at connection: the death is at `now`.
        let got = d.decode("spBv1.0/g/NDEATH/n", &payload(Some(5), vec![bd(3)]), 3000);
        assert_eq!(
            values(&got),
            [
                ("g/n/Label", 3000, 0.0, OFFLINE),
                ("g/n/Uptime", 3000, 0.0, OFFLINE),
                ("g/n/bdSeq", 3000, 0.0, OFFLINE),
                ("g/n/plc/Temperature", 3000, 0.0, OFFLINE),
            ]
        );
        // Aliases are gone with the session.
        let got = d.decode("spBv1.0/g/NDATA/n", &ndata, 1);
        assert_eq!((got.readings.len(), got.unreadable), (0, 2));
    }

    #[test]
    fn other_messages() {
        let mut d = Decoder::default();
        for topic in [
            "spBv1.0/STATE/host",
            "spBv1.0/g/NCMD/n",
            "spBv1.0/g/DCMD/n/d",
        ] {
            assert_eq!(d.decode(topic, b"anything", 1), Decoded::default());
        }
        let got = d.decode("spBv1.0/g/NDATA/n", b"\xff\xff", 1);
        assert_eq!(got.unreadable, 1);
        assert!(Decoder::handles("spBv1.0/g/NDATA/n"));
        assert!(!Decoder::handles("plant/area1/TI-101"));
    }
}
