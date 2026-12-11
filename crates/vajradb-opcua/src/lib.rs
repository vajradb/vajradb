//! The parts of the `vajradb-opcua` connector that need no connection: reading the node list
//! ([`nodes`]), turning an OPC UA data value into a reading ([`reading`]), and what browsing
//! keeps and suggests ([`maybe_number`], [`tag_for`]), and the rules choosing and naming what
//! it lists ([`rules`], [`choose`], [`glob`]). Times are milliseconds since the Unix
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
    clean(&path.join("/"))
}

/// A browse rule: whether the variables it matches become tags (`include`) or not, what they
/// must match (every condition given), and for an `include`, the tag template.
#[derive(Debug, PartialEq)]
pub struct Rule {
    pub include: bool,
    /// A glob over the browse path joined by `/` ([`glob`]).
    pub path: Option<String>,
    /// A glob over the variable's own browse name.
    pub name: Option<String>,
    /// The type definitions of which the variable or a node above it on its path must have
    /// one: the one named, then its subtypes once `browse` has read them.
    pub type_definition: Option<Vec<NodeId>>,
    /// The DataTypes of which the variable must have one: the one named, then its subtypes once
    /// `browse` has read them.
    pub data_type: Option<Vec<NodeId>>,
    /// The tag: `{path}`, `{name}`, `{N}` (the Nth browse name from the top) and `{-N}` (the
    /// Nth from the variable) replaced; [`tag_for`] when `None`.
    pub tag: Option<String>,
}

/// A browsed variable, as rules see it: its browse path (from below the root), the type
/// definition of each node on it (null where a node has none), and its DataType if read.
pub struct Browsed<'a> {
    pub path: &'a [String],
    pub types: &'a [NodeId],
    pub data_type: Option<&'a NodeId>,
}

/// The browse rules file: one rule per line, `include` or `exclude` then tab-separated
/// conditions, `path=GLOB`, `name=GLOB`, `type=NODE ID`, `datatype=NODE ID` or the name of a
/// standard (namespace 0) data type ([`data_type`]), and for an `include`, `tag=TEMPLATE`.
/// Blank lines and lines starting with `#` are skipped. A rule holds only the types named:
/// `browse` adds their subtypes.
///
/// Errors, naming the line, on another first word, an unknown or repeated key, a node id that
/// does not parse (or for `datatype`, is not a standard data type's name either), a `tag` on an
/// `exclude`, or a template with an unknown `{...}` or an unclosed `{`.
pub fn rules(text: &str) -> Result<Vec<Rule>, String> {
    let mut out = vec![];
    for (i, line) in text.lines().enumerate() {
        let at = |m: &str| format!("line {}: {m}", i + 1);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t').map(str::trim).filter(|f| !f.is_empty());
        let include = match fields.next() {
            Some("include") => true,
            Some("exclude") => false,
            _ => {
                return Err(at(
                    "expected include or exclude, then tab-separated conditions",
                ));
            }
        };
        let mut rule = Rule {
            include,
            path: None,
            name: None,
            type_definition: None,
            data_type: None,
            tag: None,
        };
        for field in fields {
            let (key, value) = field
                .split_once('=')
                .ok_or_else(|| at(&format!("{field:?} is not key=value")))?;
            let id = || {
                value
                    .parse::<NodeId>()
                    .map_err(|_| at(&format!("{value:?} is not a node id")))
            };
            let repeated = match key {
                "path" => rule.path.replace(value.into()).is_some(),
                "name" => rule.name.replace(value.into()).is_some(),
                "type" => rule.type_definition.replace(vec![id()?]).is_some(),
                "datatype" => {
                    let t = id().or_else(|e| data_type(value).ok_or(e)).map_err(|_| {
                        at(&format!(
                            "{value:?} is not a node id or a standard data type's name"
                        ))
                    })?;
                    rule.data_type.replace(vec![t]).is_some()
                }
                "tag" if !include => return Err(at("an exclude rule has no tag")),
                "tag" => {
                    // A path long enough for any index checks the template's form.
                    expand(value, &vec![String::new(); 1 << 16]).map_err(|e| at(&e))?;
                    rule.tag.replace(value.into()).is_some()
                }
                _ => return Err(at(&format!("unknown key {key:?}"))),
            };
            if repeated {
                return Err(at(&format!("{key} is given twice")));
            }
        }
        out.push(rule);
    }
    Ok(out)
}

/// The tag of `node` under `rules`: the first rule whose conditions it all meets decides;
/// `None` if that rule is an `exclude`, or if no rule matches. An `include` whose template
/// names a browse name the path does not have (`{4}` on a path of three) does not match.
/// With no rules at all, every variable is included under [`tag_for`].
pub fn choose(rules: &[Rule], node: &Browsed) -> Option<String> {
    if rules.is_empty() {
        return Some(tag_for(node.path));
    }
    let joined = node.path.join("/");
    let name = node.path.last().map_or("", String::as_str);
    for r in rules {
        let tag = match &r.tag {
            Some(t) if r.include => match expand(t, node.path) {
                Ok(tag) => tag,
                Err(_) => continue,
            },
            _ => tag_for(node.path),
        };
        let matches = r.path.as_ref().is_none_or(|g| glob(g, &joined))
            && r.name.as_ref().is_none_or(|g| glob(g, name))
            && r.type_definition
                .as_ref()
                .is_none_or(|ts| node.types.iter().any(|t| ts.contains(t)))
            && r.data_type
                .as_ref()
                .is_none_or(|ts| node.data_type.is_some_and(|t| ts.contains(t)));
        if matches {
            return r.include.then(|| clean(&tag)).filter(|t| !t.is_empty());
        }
    }
    None
}

/// The node id of the standard (namespace 0) data type called `name`, as the OPC UA
/// specification names it (`Boolean`, `Int32`, `Double`, `Number`, `Duration`, `EUInformation`,
/// ...; case matters); `None` if there is none.
pub fn data_type(name: &str) -> Option<NodeId> {
    use opcua::types::DataTypeId;
    // ponytail: scans every numeric id for one whose generated name matches; once per rule.
    (0..=u16::MAX as u32)
        .filter_map(|i| DataTypeId::try_from(i).ok())
        .find(|t| format!("{t:?}") == name)
        .map(NodeId::from)
}

/// `template` with `{path}`, `{name}`, `{N}` and `{-N}` replaced from `path`; an error for an
/// unknown placeholder, an unclosed `{`, or an index the path does not have.
fn expand(template: &str, path: &[String]) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out += &rest[..open];
        let close = rest[open..]
            .find('}')
            .ok_or(format!("unclosed {{ in tag {template:?}"))?;
        let key = &rest[open + 1..open + close];
        let index = key.parse::<i64>().ok().and_then(|n| match n {
            1.. => path.get(n as usize - 1),
            ..0 => path
                .len()
                .checked_sub(n.unsigned_abs() as usize)
                .map(|i| &path[i]),
            0 => None,
        });
        match (key, index) {
            ("path", _) => out += &path.join("/"),
            ("name", _) => out += path.last().map_or("", String::as_str),
            (_, Some(part)) => out += part,
            _ if key.parse::<i64>().is_ok_and(|n| n != 0) => {
                return Err(format!("{{{key}}} is past the browse path"));
            }
            _ => return Err(format!("unknown {{{key}}} in tag {template:?}")),
        }
        rest = &rest[open + close + 1..];
    }
    Ok(out + rest)
}

/// Whether `text` matches the glob `pattern`: `?` is one character and `*` any run of them,
/// neither crossing a `/`; `**` is any run, across `/` too, and `**/` also matches nothing.
// ponytail: backtracking, exponential on many `*`s; fine for rule-sized patterns.
pub fn glob(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], s: &[char]) -> bool {
        match p {
            [] => s.is_empty(),
            ['*', '*', '/', rest @ ..] => {
                go(rest, s) || (0..s.len()).any(|i| s[i] == '/' && go(rest, &s[i + 1..]))
            }
            ['*', '*', rest @ ..] => (0..=s.len()).any(|i| go(rest, &s[i..])),
            ['*', rest @ ..] => (0..=s.len())
                .take_while(|&i| i == 0 || s[i - 1] != '/')
                .any(|i| go(rest, &s[i..])),
            ['?', rest @ ..] => matches!(s, [c, ..] if *c != '/') && go(rest, &s[1..]),
            [c, rest @ ..] => s.first() == Some(c) && go(rest, &s[1..]),
        }
    }
    let (p, s): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    go(&p, &s)
}

/// `s` with control characters, which a node list cannot hold, as `_`.
fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use opcua::types::{DateTime, StatusCode};

    #[test]
    fn globs() {
        for (p, s, want) in [
            ("Line1/*/PV", "Line1/Pump1/PV", true),
            ("Line1/*/PV", "Line1/Area/Pump1/PV", false),
            ("Line1/**/PV", "Line1/Area/Pump1/PV", true),
            ("Line1/**/PV", "Line1/PV", true),
            ("**/PV", "PV", true),
            ("**", "a/b", true),
            ("*PV", "a/PV", false),
            ("Pump?", "Pump1", true),
            ("Pump?", "Pump12", false),
            ("*Spare*", "MySpare2", true),
            ("PV", "pv", false),
        ] {
            assert_eq!(glob(p, s), want, "{p} {s}");
        }
    }

    #[test]
    fn rules_choose_tags() {
        let text = "# rules\n\
                    exclude\tname=*Spare*\n\
                    include\ttype=ns=2;s=MotorType\ttag=motors/{-2}/{name}\n\
                    include\tpath=Line1/**\tdatatype=Double\ttag=l1/{2}/{3}\n\
                    include\tpath=Line1/*/PV\n";
        let rules = rules(text).unwrap();
        assert_eq!(rules.len(), 4);
        let s = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let motor = NodeId::new(2, "MotorType");
        let double = NodeId::new(0, 11u32);
        let none = NodeId::null();
        let tag = |path: &[&str], types: &[NodeId], dt: Option<&NodeId>| {
            let path = s(path);
            choose(
                &rules,
                &Browsed {
                    path: &path,
                    types,
                    data_type: dt,
                },
            )
        };
        let two = [none.clone(), none.clone()];
        assert_eq!(
            tag(
                &["Line1", "M1", "Speed"],
                &[none.clone(), motor.clone(), none.clone()],
                None
            ),
            Some("motors/M1/Speed".into())
        );
        assert_eq!(
            tag(
                &["Line1", "M1", "Spare"],
                &[none.clone(), motor.clone(), none.clone()],
                None
            ),
            None
        );
        let three = [none.clone(), none.clone(), none.clone()];
        assert_eq!(
            tag(&["Line1", "P1", "PV"], &three, Some(&double)),
            Some("l1/P1/PV".into())
        );
        // Not a Double: the next rule.
        assert_eq!(
            tag(&["Line1", "P1", "PV"], &three, Some(&NodeId::new(0, 6u32))),
            Some("Line1/P1/PV".into())
        );
        // {3} is past a path of two: that rule does not match, and no other does.
        assert_eq!(tag(&["Line1", "PV"], &two, Some(&double)), None);
        assert_eq!(tag(&["Line2", "P1", "PV"], &three, None), None);
        // No rules: everything, as browse suggests.
        let path = s(&["a", "b"]);
        let all = Browsed {
            path: &path,
            types: &two,
            data_type: None,
        };
        assert_eq!(choose(&[], &all), Some("a/b".into()));

        for (bad, error) in [
            ("keep\tname=x", "line 1: expected include"),
            ("include\tname", "line 1: \"name\" is not key=value"),
            ("include\tcolour=red", "line 1: unknown key \"colour\""),
            ("include\tname=a\tname=b", "line 1: name is given twice"),
            ("\ninclude\ttype=x", "line 2: \"x\" is not a node id"),
            (
                "include\tdatatype=Dubble",
                "line 1: \"Dubble\" is not a node id or a standard data type's name",
            ),
            (
                "include\ttype=Double",
                "line 1: \"Double\" is not a node id",
            ),
            ("exclude\ttag=a", "line 1: an exclude rule has no tag"),
            ("include\ttag={nme}", "line 1: unknown {nme}"),
            ("include\ttag={0}", "line 1: unknown {0}"),
            ("include\ttag=a{1", "line 1: unclosed {"),
        ] {
            let e = super::rules(bad).unwrap_err();
            assert!(e.starts_with(error), "{bad:?}: {e}");
        }
    }

    #[test]
    fn data_types_by_name() {
        for (name, id) in [
            ("Boolean", 1u32),
            ("Int32", 6),
            ("Float", 10),
            ("Double", 11),
            ("Number", 26),
            ("Duration", 290),
        ] {
            assert_eq!(data_type(name), Some(NodeId::new(0, id)), "{name}");
        }
        for name in ["double", "Dubble", "", "i=11"] {
            assert_eq!(data_type(name), None, "{name}");
        }
        let rule = &rules("include\tdatatype=Double").unwrap()[0];
        assert_eq!(rule.data_type, Some(vec![NodeId::new(0, 11u32)]));
        assert_eq!(rules("include\tdatatype=i=11").unwrap()[0], *rule);
    }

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
