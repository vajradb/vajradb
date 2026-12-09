//! The parts of the `vajradb-modbus` connector that need no connection: reading the register
//! map ([`map`]), grouping a device's registers into as few requests as Modbus allows
//! ([`group`]), and turning the registers read into values ([`Point::value`]). The binary
//! (`src/main.rs`) polls, buffers and sends.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// Quality of a tag whose device did not answer: a timeout, a refused connection or a broken
/// line (OPC UA's BadCommunicationError).
pub const BAD_NO_ANSWER: u32 = 0x8005_0000;
/// Quality of a tag whose read the device answered with a Modbus exception, such as an
/// illegal data address (OPC UA's BadDeviceFailure).
pub const BAD_EXCEPTION: u32 = 0x808B_0000;

/// Most registers in one read (function codes 3 and 4), from the Modbus specification.
pub const MAX_REGISTERS: u16 = 125;
/// Most coils or discrete inputs in one read (function codes 1 and 2).
pub const MAX_BITS: u16 = 2000;

/// How a device is reached.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Link {
    /// Modbus TCP to `host:port`.
    Tcp(String),
    /// Modbus RTU on a serial line: its path, baud rate, parity (`N`, `E` or `O`) and stop
    /// bits (1 or 2); always 8 data bits.
    Rtu {
        path: String,
        baud: u32,
        parity: char,
        stop: u8,
    },
}

/// A device: a unit id on a link, polled every `interval`.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub name: String,
    pub link: Link,
    pub unit: u8,
    pub interval: Duration,
}

/// The four Modbus data tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Coil,
    Discrete,
    Input,
    Holding,
}

impl Kind {
    /// Whether this table holds bits (coils, discrete inputs) rather than 16-bit registers.
    pub fn bits(self) -> bool {
        matches!(self, Kind::Coil | Kind::Discrete)
    }
}

/// What a point's register or registers hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    /// A coil or discrete input, or a register read as 1 if not zero.
    Bool,
    U16,
    I16,
    U32,
    I32,
    F32,
}

impl Type {
    /// Registers (or bits) the value takes.
    pub fn width(self) -> u16 {
        match self {
            Type::Bool | Type::U16 | Type::I16 => 1,
            Type::U32 | Type::I32 | Type::F32 => 2,
        }
    }
}

/// One tag of the map: where its value is and how to read it.
#[derive(Clone, Debug, PartialEq)]
pub struct Point {
    pub kind: Kind,
    /// The protocol address of its first register (0 to 65535), not a 4xxxx reference.
    pub address: u16,
    pub ty: Type,
    /// For 32-bit types: the low word comes first (in the lower address).
    pub swap: bool,
    pub scale: f64,
    pub offset: f64,
    pub tag: String,
}

impl Point {
    /// The value in `words`, the registers (or bits, as 0 and 1) read from address `start`
    /// on: `raw * scale + offset`. `None` if it is not finite (a NaN float, say).
    ///
    /// Panics if `words` does not hold the point's registers.
    pub fn value(&self, start: u16, words: &[u16]) -> Option<f64> {
        let at = usize::from(self.address - start);
        let w = &words[at..at + usize::from(self.ty.width())];
        let long = || {
            let (hi, lo) = if self.swap {
                (w[1], w[0])
            } else {
                (w[0], w[1])
            };
            u32::from(hi) << 16 | u32::from(lo)
        };
        let raw = match self.ty {
            Type::Bool => f64::from(u8::from(w[0] != 0)),
            Type::U16 => f64::from(w[0]),
            Type::I16 => f64::from(w[0] as i16),
            Type::U32 => f64::from(long()),
            Type::I32 => f64::from(long() as i32),
            Type::F32 => f64::from(f32::from_bits(long())),
        };
        Some(raw * self.scale + self.offset).filter(|v| v.is_finite())
    }
}

/// The register map: its devices, and each device's points (by device name).
#[derive(Debug, PartialEq)]
pub struct Map {
    pub devices: Vec<Device>,
    pub points: HashMap<String, Vec<Point>>,
}

impl Map {
    /// How many tags the map has.
    pub fn tags(&self) -> usize {
        self.points.values().map(Vec::len).sum()
    }
}

/// Reads the register map. One line per device or tag, fields separated by tabs, spaces around
/// each trimmed; blank lines and lines starting with `#` are skipped.
///
/// - A device: `device`, its name, its link, its unit id (0 to 255) and its poll interval in
///   milliseconds. The link is `tcp:HOST[:PORT]` (port 502 if left out) or
///   `rtu:PATH:BAUD[:FRAME]`, the frame `8N1` (the default), `8E1`, `8O1` or `8N2`.
/// - A tag: the device's name, the register kind (`coil`, `discrete`, `input`, `holding`), the
///   address (0 to 65535), the type (`bool`, `u16`, `i16`, `u32`, `i32`, `f32`; a 32-bit type
///   with `-swap` when the low word comes first), optionally a scale and an offset (the value
///   stored is `raw * scale + offset`), and last the tag.
///
/// Errors, naming the line, on a malformed line, an unknown device, a coil or discrete input
/// that is not `bool`, a value running past address 65535, or a device or tag listed twice;
/// and on a map with no tag.
pub fn map(text: &str) -> Result<Map, String> {
    let lines = text.lines().enumerate().filter_map(|(i, line)| {
        let skip = line.trim().is_empty() || line.trim_start().starts_with('#');
        (!skip).then(|| {
            let fields: Vec<&str> = line.split('\t').map(str::trim).collect();
            (i + 1, fields)
        })
    });
    let mut devices = vec![];
    let mut points: HashMap<String, Vec<Point>> = HashMap::new();
    let mut tags = HashSet::new();
    // Devices first, so a tag may come before its device.
    for (n, f) in lines.clone().filter(|(_, f)| f[0] == "device") {
        let d = device(&f).map_err(|e| format!("line {n}: {e}"))?;
        if points.insert(d.name.clone(), vec![]).is_some() {
            return Err(format!("line {n}: device {:?} is listed twice", d.name));
        }
        devices.push(d);
    }
    for (n, f) in lines.filter(|(_, f)| f[0] != "device") {
        let at = |e: String| format!("line {n}: {e}");
        let p = point(&f).map_err(at)?;
        let list = points
            .get_mut(f[0])
            .ok_or_else(|| at(format!("no device {:?}", f[0])))?;
        if !tags.insert(p.tag.clone()) {
            return Err(at(format!("tag {:?} is listed twice", p.tag)));
        }
        list.push(p);
    }
    if tags.is_empty() {
        return Err("the map has no tags".into());
    }
    Ok(Map { devices, points })
}

fn number<T: std::str::FromStr>(field: &str, what: &str) -> Result<T, String> {
    field
        .parse()
        .map_err(|_| format!("{field:?} is not {what}"))
}

/// A device line: `device NAME LINK UNIT INTERVAL_MS`.
fn device(f: &[&str]) -> Result<Device, String> {
    let [_, name, link, unit, interval] = f else {
        return Err("expected device, a name, a link, a unit id and an interval".into());
    };
    if name.is_empty() {
        return Err("the device name is empty".into());
    }
    let ms: u64 = number(interval, "an interval in milliseconds")?;
    if ms == 0 {
        return Err("the interval is 0".into());
    }
    Ok(Device {
        name: name.to_string(),
        link: parse_link(link)?,
        unit: number(unit, "a unit id (0 to 255)")?,
        interval: Duration::from_millis(ms),
    })
}

fn parse_link(s: &str) -> Result<Link, String> {
    if let Some(addr) = s.strip_prefix("tcp:") {
        if addr.is_empty() {
            return Err("tcp: needs a host".into());
        }
        let has_port = addr
            .rsplit_once(':')
            .is_some_and(|(_, p)| p.parse::<u16>().is_ok());
        let addr = if has_port {
            addr.to_string()
        } else {
            format!("{addr}:502")
        };
        return Ok(Link::Tcp(addr));
    }
    let rest = s
        .strip_prefix("rtu:")
        .ok_or_else(|| format!("{s:?} is not a link (tcp:HOST[:PORT] or rtu:PATH:BAUD)"))?;
    let bad = || format!("{s:?} is not rtu:PATH:BAUD[:FRAME]");
    let (head, last) = rest.rsplit_once(':').ok_or_else(bad)?;
    let (path, baud, frame) = match last.parse::<u32>() {
        Ok(baud) => (head, baud, "8N1"),
        Err(_) => {
            let (path, baud) = head.rsplit_once(':').ok_or_else(bad)?;
            (path, baud.parse().map_err(|_| bad())?, last)
        }
    };
    let (parity, stop) = match frame {
        "8N1" => ('N', 1),
        "8E1" => ('E', 1),
        "8O1" => ('O', 1),
        "8N2" => ('N', 2),
        _ => return Err(format!("frame {frame:?} is not 8N1, 8E1, 8O1 or 8N2")),
    };
    if path.is_empty() || baud == 0 {
        return Err(bad());
    }
    Ok(Link::Rtu {
        path: path.to_string(),
        baud,
        parity,
        stop,
    })
}

/// A tag line: `DEVICE KIND ADDRESS TYPE [SCALE [OFFSET]] TAG`.
fn point(f: &[&str]) -> Result<Point, String> {
    let (scale, offset) = match f.len() {
        5 => ("1", "0"),
        6 => (f[4], "0"),
        7 => (f[4], f[5]),
        _ => {
            return Err(
                "expected a device, a kind, an address, a type, [a scale, [an offset,]] a tag"
                    .into(),
            );
        }
    };
    let kind = match f[1] {
        "coil" => Kind::Coil,
        "discrete" => Kind::Discrete,
        "input" => Kind::Input,
        "holding" => Kind::Holding,
        k => return Err(format!("{k:?} is not coil, discrete, input or holding")),
    };
    let address: u16 = number(f[2], "an address (0 to 65535)")?;
    let (name, swap) = match f[3].strip_suffix("-swap") {
        Some(name) => (name, true),
        None => (f[3], false),
    };
    let ty = match name {
        "bool" => Type::Bool,
        "u16" => Type::U16,
        "i16" => Type::I16,
        "u32" => Type::U32,
        "i32" => Type::I32,
        "f32" => Type::F32,
        _ => return Err(format!("{:?} is not a type", f[3])),
    };
    if swap && ty.width() != 2 {
        return Err(format!("{:?}: only 32-bit types have a word order", f[3]));
    }
    if kind.bits() && ty != Type::Bool {
        return Err(format!("a {} is a bool, not {}", f[1], f[3]));
    }
    if u32::from(address) + u32::from(ty.width()) > 65536 {
        return Err(format!("{} at {address} runs past address 65535", f[3]));
    }
    let tag = f[f.len() - 1];
    if tag.is_empty() {
        return Err("the tag is empty".into());
    }
    let finite = |s: &str, what| {
        number::<f64>(s, what).and_then(|v| {
            v.is_finite()
                .then_some(v)
                .ok_or(format!("{s:?} is not {what}"))
        })
    };
    Ok(Point {
        kind,
        address,
        ty,
        swap,
        scale: finite(scale, "a scale")?,
        offset: finite(offset, "an offset")?,
        tag: tag.to_string(),
    })
}

/// One read request: `count` registers (or bits) of `kind` from `start`, and the points they
/// hold.
#[derive(Debug, PartialEq)]
pub struct Read {
    pub kind: Kind,
    pub start: u16,
    pub count: u16,
    pub points: Vec<Point>,
}

/// Groups one device's points into as few reads as Modbus allows: points of one kind whose
/// registers touch or overlap share a read, up to [`MAX_REGISTERS`] registers or [`MAX_BITS`]
/// bits. Registers no point maps are never read, since devices may refuse them.
pub fn group(mut points: Vec<Point>) -> Vec<Read> {
    points.sort_by_key(|p| (p.kind, p.address));
    let mut reads: Vec<Read> = vec![];
    for p in points {
        let end = u32::from(p.address) + u32::from(p.ty.width());
        let max = if p.kind.bits() {
            MAX_BITS
        } else {
            MAX_REGISTERS
        };
        if let Some(r) = reads.last_mut() {
            let r_end = u32::from(r.start) + u32::from(r.count);
            let new_end = r_end.max(end);
            if r.kind == p.kind
                && u32::from(p.address) <= r_end
                && new_end - u32::from(r.start) <= u32::from(max)
            {
                r.count = (new_end - u32::from(r.start)) as u16;
                r.points.push(p);
                continue;
            }
        }
        reads.push(Read {
            kind: p.kind,
            start: p.address,
            count: p.ty.width(),
            points: vec![p],
        });
    }
    reads
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(kind: Kind, address: u16, ty: Type) -> Point {
        Point {
            kind,
            address,
            ty,
            swap: false,
            scale: 1.0,
            offset: 0.0,
            tag: format!("{kind:?}{address}"),
        }
    }

    #[test]
    fn maps() {
        let text = "# a comment\n\
            plc\tholding\t10\tf32-swap\t0.5\t-1\tplant/TI-101\n\
            device\tplc\ttcp:10.0.0.5\t1\t1000\n\
            device\tmeter\trtu:/dev/ttyUSB0:19200:8E1\t3\t500\n\
            \n meter \t coil \t 0 \t bool \t plant/running \n\
            meter\tinput\t65535\tu16\t10\tplant/flow\n";
        let m = map(text).unwrap();
        assert_eq!(m.tags(), 3);
        assert_eq!(
            m.devices,
            [
                Device {
                    name: "plc".into(),
                    link: Link::Tcp("10.0.0.5:502".into()),
                    unit: 1,
                    interval: Duration::from_secs(1),
                },
                Device {
                    name: "meter".into(),
                    link: Link::Rtu {
                        path: "/dev/ttyUSB0".into(),
                        baud: 19200,
                        parity: 'E',
                        stop: 1
                    },
                    unit: 3,
                    interval: Duration::from_millis(500),
                },
            ]
        );
        let plc = &m.points["plc"][0];
        assert_eq!(
            (
                plc.kind,
                plc.address,
                plc.ty,
                plc.swap,
                plc.scale,
                plc.offset
            ),
            (Kind::Holding, 10, Type::F32, true, 0.5, -1.0)
        );
        assert_eq!(plc.tag, "plant/TI-101");
        let flow = &m.points["meter"][1];
        assert_eq!((flow.scale, flow.offset, flow.ty), (10.0, 0.0, Type::U16));
        for (link, want) in [
            ("tcp:plc1:5020", Link::Tcp("plc1:5020".into())),
            ("tcp:[::1]", Link::Tcp("[::1]:502".into())),
            (
                "rtu:COM3:9600",
                Link::Rtu {
                    path: "COM3".into(),
                    baud: 9600,
                    parity: 'N',
                    stop: 1,
                },
            ),
            (
                "rtu:/dev/ttyS0:9600:8N2",
                Link::Rtu {
                    path: "/dev/ttyS0".into(),
                    baud: 9600,
                    parity: 'N',
                    stop: 2,
                },
            ),
        ] {
            assert_eq!(parse_link(link).unwrap(), want, "{link}");
        }
    }

    #[test]
    fn bad_maps() {
        // Device lines alone; tag lines after a device line, so on line 2.
        for (bad, error) in [
            ("device\tplc\ttcp:h\t1", "line 1: expected device"),
            (
                "device\tplc\tudp:h\t1\t100",
                "line 1: \"udp:h\" is not a link",
            ),
            (
                "device\tplc\trtu:/dev/x\t1\t100",
                "line 1: \"rtu:/dev/x\" is not",
            ),
            (
                "device\tplc\trtu:/dev/x:9600:7E1\t1\t100",
                "line 1: frame \"7E1\"",
            ),
            (
                "device\tplc\ttcp:h\t256\t100",
                "line 1: \"256\" is not a unit id",
            ),
            ("device\tplc\ttcp:h\t1\t0", "line 1: the interval is 0"),
            (
                "device\tp\ttcp:h\t1\t9\ndevice\tp\ttcp:h\t2\t9",
                "line 2: device \"p\" is listed twice",
            ),
            ("plc\tholding\t0\tu16\ta", "line 1: no device \"plc\""),
            ("# nothing", "the map has no tags"),
        ] {
            let e = map(bad).unwrap_err();
            assert!(e.starts_with(error), "{bad:?}: {e}");
        }
        for (bad, error) in [
            ("plc\tholding\t0\tu16", "expected a device"),
            ("plc\tregister\t0\tu16\ta", "\"register\" is not coil"),
            ("plc\tholding\t65536\tu16\ta", "\"65536\" is not an address"),
            ("plc\tholding\t0\tu64\ta", "\"u64\" is not a type"),
            ("plc\tholding\t0\tu16-swap\ta", "\"u16-swap\": only 32-bit"),
            ("plc\tcoil\t0\tu16\ta", "a coil is a bool"),
            ("plc\tholding\t65535\tf32\ta", "f32 at 65535 runs past"),
            ("plc\tholding\t0\tu16\tx\ta", "\"x\" is not a scale"),
            (
                "plc\tholding\t0\tu16\t1\tinf\ta",
                "\"inf\" is not an offset",
            ),
            ("plc\tholding\t0\tu16\t\t", "the tag is empty"),
        ] {
            let text = format!("device\tplc\ttcp:h\t1\t100\n{bad}");
            let e = map(&text).unwrap_err();
            assert!(e.starts_with(&format!("line 2: {error}")), "{bad:?}: {e}");
        }
        let twice = "device\tplc\ttcp:h\t1\t100\nplc\tholding\t0\tu16\ta\nplc\tcoil\t0\tbool\ta";
        assert!(
            map(twice)
                .unwrap_err()
                .starts_with("line 3: tag \"a\" is listed twice")
        );
    }

    #[test]
    fn values_of_every_type_and_word_order() {
        let p = |ty, swap, address| Point {
            swap,
            ..point(Kind::Holding, address, ty)
        };
        // Registers from address 100: 0x4144 0x0000 is 12.25f32 high word first.
        let words = [
            0x4144, 0x0000, 0x0000, 0x4144, 0xFED4, 0xEE6B, 0x2800, 0, 0x7FC0, 0,
        ];
        assert_eq!(p(Type::F32, false, 100).value(100, &words), Some(12.25));
        assert_eq!(p(Type::F32, true, 102).value(100, &words), Some(12.25));
        assert_eq!(p(Type::I16, false, 104).value(100, &words), Some(-300.0));
        assert_eq!(p(Type::U16, false, 104).value(100, &words), Some(65236.0));
        // 0xEE6B2800 = 4_000_000_000; as i32 -294_967_296.
        assert_eq!(p(Type::U32, false, 105).value(100, &words), Some(4e9));
        assert_eq!(
            p(Type::I32, false, 105).value(100, &words),
            Some(-294_967_296.0)
        );
        assert_eq!(p(Type::U32, true, 106).value(100, &words), Some(10240.0));
        assert_eq!(
            p(Type::I32, true, 105).value(100, &words),
            Some(f64::from(0x2800_EE6Bu32))
        );
        assert_eq!(p(Type::Bool, false, 104).value(100, &words), Some(1.0));
        assert_eq!(p(Type::Bool, false, 107).value(100, &words), Some(0.0));
        // A NaN float is no value.
        assert_eq!(p(Type::F32, false, 108).value(100, &words), None);
        let scaled = Point {
            scale: 0.1,
            offset: -40.0,
            ..point(Kind::Input, 0, Type::U16)
        };
        assert!((scaled.value(0, &[655]).unwrap() - 25.5).abs() < 1e-9);
        assert_eq!(
            point(Kind::Coil, 7, Type::Bool).value(5, &[0, 0, 1]),
            Some(1.0)
        );
    }

    #[test]
    fn grouping() {
        let r = |kind, start, count, n| (kind, start, count, n);
        let shape = |reads: Vec<Read>| -> Vec<_> {
            reads
                .iter()
                .map(|x| r(x.kind, x.start, x.count, x.points.len()))
                .collect()
        };
        // Touching and overlapping registers share a read; a gap or another kind does not.
        let points = vec![
            point(Kind::Holding, 12, Type::F32),
            point(Kind::Holding, 10, Type::U32),
            point(Kind::Holding, 13, Type::U16),
            point(Kind::Holding, 15, Type::U16),
            point(Kind::Input, 14, Type::U16),
            point(Kind::Coil, 0, Type::Bool),
            point(Kind::Coil, 1, Type::Bool),
        ];
        assert_eq!(
            shape(group(points)),
            [
                r(Kind::Coil, 0, 2, 2),
                r(Kind::Input, 14, 1, 1),
                r(Kind::Holding, 10, 4, 3),
                r(Kind::Holding, 15, 1, 1),
            ]
        );
        // 130 neighbouring registers: 125 then 5; a 32-bit value is never split.
        let many = (0..130).map(|a| point(Kind::Input, a, Type::U16)).collect();
        assert_eq!(
            shape(group(many)),
            [r(Kind::Input, 0, 125, 125), r(Kind::Input, 125, 5, 5)]
        );
        let mut longs: Vec<Point> = (0..62)
            .map(|i| point(Kind::Input, 2 * i, Type::F32))
            .collect();
        longs.push(point(Kind::Input, 124, Type::F32));
        assert_eq!(
            shape(group(longs)),
            [r(Kind::Input, 0, 124, 62), r(Kind::Input, 124, 2, 1)]
        );
        // 2001 coils: 2000 then 1.
        let coils = (0..2001)
            .map(|a| point(Kind::Coil, a, Type::Bool))
            .collect();
        assert_eq!(
            shape(group(coils)),
            [r(Kind::Coil, 0, 2000, 2000), r(Kind::Coil, 2000, 1, 1)]
        );
    }
}
