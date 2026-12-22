//! ruamel.yaml's `Composer`, `VersionedResolver` and `SafeConstructor`: events to
//! a graph of nodes, the tags of nodes without one, and the Python objects the
//! nodes stand for.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex_automata::meta::Regex;
use regex_automata::util::syntax;
use regex_automata::{Anchored, Input};

use super::parser::{EventKind, Parser};
use super::{Error, Mark, Marked};
use crate::py;

/// The Python objects a YAML document is constructed as. They're a graph: an
/// alias is the very object its anchor is, and a collection may contain itself.
#[derive(Debug, Clone)]
pub struct Yaml {
    objects: Vec<Data>,
    root: Obj,
}

/// One of the objects of a [`Yaml`] document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Obj(usize);

/// A Python object.
#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    None,
    Bool(bool),
    Int(Int),
    Float(f64),
    Str(String),
    /// From `!!binary`.
    Bytes(Vec<u8>),
    /// A `datetime.date` or `datetime.datetime`.
    Timestamp(Timestamp),
    List(Vec<Obj>),
    /// A list used as a mapping key, or an item of `!!pairs`.
    Tuple(Vec<Obj>),
    /// Items in order, with keys unique as Python compares them.
    Dict(Vec<(Obj, Obj)>),
    /// From `!!omap`: ruamel.yaml's `ordereddict`, a `dict`.
    OrderedDict(Vec<(Obj, Obj)>),
    /// From `!!set`.
    Set(Vec<Obj>),
}

/// A Python integer: one of 64 bits, or a bigger one's decimal digits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Int {
    Small(i64),
    Big { negative: bool, digits: String },
}

impl std::fmt::Display for Int {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Int::Small(n) => write!(f, "{n}"),
            Int::Big { negative, digits } => {
                write!(f, "{}{digits}", if *negative { "-" } else { "" })
            }
        }
    }
}

impl Int {
    fn negate(self) -> Int {
        match self {
            Int::Small(n) => match n.checked_neg() {
                Some(m) => Int::Small(m),
                None => Int::Big {
                    negative: false,
                    digits: n.unsigned_abs().to_string(),
                },
            },
            Int::Big { negative, digits } => Int::from_magnitude(!negative, digits),
        }
    }

    /// From a sign and decimal digits without leading zeros.
    fn from_magnitude(negative: bool, digits: String) -> Int {
        let text = if negative {
            format!("-{digits}")
        } else {
            digits.clone()
        };
        match text.parse::<i64>() {
            Ok(n) => Int::Small(n),
            Err(_) => Int::Big { negative, digits },
        }
    }

    /// Whether it equals the float (as Python compares them).
    fn equals_float(&self, x: f64) -> bool {
        if x.fract() != 0.0 || !x.is_finite() {
            return false;
        }
        match self {
            Int::Small(n) => py::cmp_int_float(*n, x) == Some(std::cmp::Ordering::Equal),
            Int::Big { .. } => format!("{x:.0}") == self.to_string(),
        }
    }
}

/// A `datetime.date`, or with a time, a `datetime.datetime`.
#[derive(Debug, Clone, PartialEq)]
pub struct Timestamp {
    pub year: i64,
    pub month: i64,
    pub day: i64,
    pub time: Option<Time>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Time {
    pub hour: i64,
    pub minute: i64,
    pub second: i64,
    pub microsecond: i64,
    /// The time zone: its UTC offset in minutes, and name as written.
    pub zone: Option<(i64, String)>,
}

impl Data {
    /// The Python class name.
    pub fn type_name(&self) -> &'static str {
        match self {
            Data::None => "NoneType",
            Data::Bool(_) => "bool",
            Data::Int(_) => "int",
            Data::Float(_) => "float",
            Data::Str(_) => "str",
            Data::Bytes(_) => "bytes",
            Data::Timestamp(t) if t.time.is_some() => "datetime",
            Data::Timestamp(_) => "date",
            Data::List(_) => "list",
            Data::Tuple(_) => "tuple",
            Data::Dict(_) => "dict",
            Data::OrderedDict(_) => "ordereddict",
            Data::Set(_) => "set",
        }
    }

    /// A number as an integer (`Ok`) or a float (`Err`); `bool` is an `int`.
    fn number(&self) -> Option<std::result::Result<Int, f64>> {
        match self {
            Data::Bool(b) => Some(Ok(Int::Small(i64::from(*b)))),
            Data::Int(i) => Some(Ok(i.clone())),
            Data::Float(x) => Some(Err(*x)),
            _ => None,
        }
    }
}

impl Yaml {
    pub fn root(&self) -> Obj {
        self.root
    }

    pub fn get(&self, obj: Obj) -> &Data {
        &self.objects[obj.0]
    }

    /// Python's `str()`.
    pub fn str(&self, obj: Obj) -> String {
        py_str(&self.objects, obj)
    }

    /// Python's `repr()`.
    pub fn repr(&self, obj: Obj) -> String {
        py_repr(&self.objects, obj)
    }
}

fn py_str(objects: &[Data], obj: Obj) -> String {
    match &objects[obj.0] {
        Data::Str(s) => s.clone(),
        Data::Timestamp(t) => t.to_string(),
        _ => py_repr(objects, obj),
    }
}

/// Python's (3.11's) `repr()`, which shows a collection inside itself as `[...]`.
fn py_repr(objects: &[Data], obj: Obj) -> String {
    fn write(objects: &[Data], obj: Obj, active: &mut Vec<Obj>, out: &mut String) {
        let data = &objects[obj.0];
        let items = |v: &[Obj], active: &mut Vec<Obj>, out: &mut String| {
            for (i, &o) in v.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write(objects, o, active, out);
            }
        };
        let empty = match data {
            Data::List(v) | Data::Tuple(v) | Data::Set(v) => v.is_empty(),
            Data::Dict(m) | Data::OrderedDict(m) => m.is_empty(),
            _ => false,
        };
        if !empty && active.contains(&obj) {
            out.push_str(match data {
                Data::List(_) => "[...]",
                Data::Tuple(_) => "(...)",
                Data::Dict(_) => "{...}",
                Data::Set(_) => "set(...)",
                _ => "...",
            });
            return;
        }
        active.push(obj);
        match data {
            Data::None => out.push_str("None"),
            Data::Bool(b) => out.push_str(if *b { "True" } else { "False" }),
            Data::Int(i) => out.push_str(&i.to_string()),
            Data::Float(x) => out.push_str(&py::float_repr(*x)),
            Data::Str(s) => out.push_str(&py::repr(s)),
            Data::Bytes(b) => out.push_str(&bytes_repr(b)),
            Data::Timestamp(t) => out.push_str(&t.repr()),
            Data::List(v) => {
                out.push('[');
                items(v, active, out);
                out.push(']');
            }
            Data::Tuple(v) => {
                out.push('(');
                items(v, active, out);
                out.push_str(if v.len() == 1 { ",)" } else { ")" });
            }
            Data::Set(v) if v.is_empty() => out.push_str("set()"),
            Data::Set(v) => {
                out.push('{');
                items(v, active, out);
                out.push('}');
            }
            Data::Dict(m) => {
                out.push('{');
                for (i, &(k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write(objects, k, active, out);
                    out.push_str(": ");
                    write(objects, v, active, out);
                }
                out.push('}');
            }
            Data::OrderedDict(m) if m.is_empty() => out.push_str("ordereddict()"),
            Data::OrderedDict(m) => {
                // the items as a list of (new) tuples
                out.push_str("ordereddict([");
                for (i, &(k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push('(');
                    write(objects, k, active, out);
                    out.push_str(", ");
                    write(objects, v, active, out);
                    out.push(')');
                }
                out.push_str("])");
            }
        }
        active.pop();
    }
    let mut out = String::new();
    write(objects, obj, &mut Vec::new(), &mut out);
    out
}

/// Python's `==` for objects that can be dict keys; first `is`, as a dict
/// compares keys.
fn py_eq(objects: &[Data], a: Obj, b: Obj) -> bool {
    if a == b {
        return true;
    }
    let (x, y) = (&objects[a.0], &objects[b.0]);
    if let (Some(m), Some(n)) = (x.number(), y.number()) {
        return match (m, n) {
            (Ok(m), Ok(n)) => m == n,
            (Ok(i), Err(f)) | (Err(f), Ok(i)) => i.equals_float(f),
            (Err(f), Err(g)) => f == g,
        };
    }
    match (x, y) {
        (Data::None, Data::None) => true,
        (Data::Str(s), Data::Str(t)) => s == t,
        (Data::Bytes(s), Data::Bytes(t)) => s == t,
        (Data::Timestamp(s), Data::Timestamp(t)) => s.py_eq(t),
        (Data::Tuple(s), Data::Tuple(t)) => {
            s.len() == t.len() && s.iter().zip(t).all(|(&p, &q)| py_eq(objects, p, q))
        }
        _ => false,
    }
}

/// Python's `hash()`, which fails for a list, dict or set (in a tuple too).
fn py_hash(objects: &[Data], obj: Obj) -> Result<()> {
    let name = match &objects[obj.0] {
        Data::Tuple(items) => return items.iter().try_for_each(|&o| py_hash(objects, o)),
        Data::List(_) => "list",
        Data::Dict(_) => "dict",
        Data::OrderedDict(_) => "ordereddict",
        Data::Set(_) => "set",
        _ => return Ok(()),
    };
    Err(Error::new(
        "TypeError",
        format!("unhashable type: '{name}'"),
    ))
}

/// Where the key is in a dict's items.
fn dict_find(objects: &[Data], items: &[(Obj, Obj)], key: Obj) -> Option<usize> {
    items.iter().position(|&(k, _)| py_eq(objects, k, key))
}

/// Where the keys of a dict being built are, to find one without looking
/// through them all: by its text for a string (which equals no key of another
/// type), and among the few others by comparing.
#[derive(Default)]
struct KeyIndex {
    strings: HashMap<String, usize>,
    others: Vec<usize>,
}

impl KeyIndex {
    fn find(&self, objects: &[Data], items: &[(Obj, Obj)], key: Obj) -> Option<usize> {
        match &objects[key.0] {
            Data::Str(s) => self.strings.get(s).copied(),
            _ => self
                .others
                .iter()
                .copied()
                .find(|&at| py_eq(objects, items[at].0, key)),
        }
    }

    /// Note the key just added as the item at `at`.
    fn add(&mut self, objects: &[Data], key: Obj, at: usize) {
        match &objects[key.0] {
            Data::Str(s) => {
                self.strings.insert(s.clone(), at);
            }
            _ => self.others.push(at),
        }
    }
}

fn bytes_repr(b: &[u8]) -> String {
    let quote = if b.contains(&b'\'') && !b.contains(&b'"') {
        '"'
    } else {
        '\''
    };
    let mut out = format!("b{quote}");
    for &c in b {
        match c {
            b'\\' => out.push_str("\\\\"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            c if c as char == quote => {
                out.push('\\');
                out.push(quote);
            }
            0x20..=0x7e => out.push(c as char),
            c => out.push_str(&format!("\\x{c:02x}")),
        }
    }
    out.push(quote);
    out
}

impl std::fmt::Display for Timestamp {
    /// Python's `str()` of the date or datetime.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)?;
        if let Some(t) = &self.time {
            write!(f, " {:02}:{:02}:{:02}", t.hour, t.minute, t.second)?;
            if t.microsecond != 0 {
                write!(f, ".{:06}", t.microsecond)?;
            }
            if let Some((off, _)) = t.zone {
                let sign = if off < 0 { '-' } else { '+' };
                write!(f, "{sign}{:02}:{:02}", off.abs() / 60, off.abs() % 60)?;
            }
        }
        Ok(())
    }
}

impl Timestamp {
    fn repr(&self) -> String {
        match &self.time {
            None => format!("datetime.date({}, {}, {})", self.year, self.month, self.day),
            Some(t) => {
                let mut fields = vec![self.year, self.month, self.day, t.hour, t.minute];
                if t.second != 0 || t.microsecond != 0 {
                    fields.push(t.second);
                }
                if t.microsecond != 0 {
                    fields.push(t.microsecond);
                }
                let mut s = fields
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                if let Some((off, name)) = &t.zone {
                    s.push_str(&format!(
                        ", tzinfo=datetime.timezone(datetime.timedelta({}), {})",
                        timedelta_args(off * 60),
                        py::repr(name)
                    ));
                }
                format!("datetime.datetime({s})")
            }
        }
    }

    /// Python's `==`: dates by day; datetimes with time zones by instant, without
    /// by fields; never a date and a datetime, or a datetime with a time zone and
    /// one without.
    fn py_eq(&self, other: &Timestamp) -> bool {
        match (&self.time, &other.time) {
            (None, None) => {
                (self.year, self.month, self.day) == (other.year, other.month, other.day)
            }
            (Some(a), Some(b)) => match (&a.zone, &b.zone) {
                (None, None) => self == other,
                (Some(_), Some(_)) => self.utc_micros() == other.utc_micros(),
                _ => false,
            },
            _ => false,
        }
    }

    fn utc_micros(&self) -> i128 {
        let t = self.time.as_ref().unwrap();
        let days = days_from_civil(self.year, self.month, self.day) as i128;
        let offset = t.zone.as_ref().map_or(0, |z| z.0);
        let minutes = days * 1440 + (t.hour * 60 + t.minute - offset) as i128;
        (minutes * 60 + t.second as i128) * 1_000_000 + t.microsecond as i128
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe
}

// the composer

#[derive(Debug, Clone)]
enum NodeKind {
    Scalar(String),
    Seq(Vec<usize>),
    Map(Vec<(usize, usize)>),
}

#[derive(Debug, Clone)]
struct Node {
    tag: String,
    kind: NodeKind,
    start: Mark,
    anchor: Option<String>,
    /// The items merged in with `<<` keys (after `flatten_mapping`).
    merge: Option<Vec<(usize, usize)>>,
}

impl Node {
    fn id(&self) -> &'static str {
        match self.kind {
            NodeKind::Scalar(_) => "scalar",
            NodeKind::Seq(_) => "sequence",
            NodeKind::Map(_) => "mapping",
        }
    }
}

const TAG: &str = "tag:yaml.org,2002:";

fn yaml_tag(name: &str) -> String {
    format!("{TAG}{name}")
}

/// How deeply collections may nest, for the stack's sake. (miniwdl lets Python
/// recurse until the stack runs out.)
const MAX_DEPTH: usize = 10_000;

type Result<T> = std::result::Result<T, Error>;

/// A collection the constructor fills in after constructing it empty: a
/// generator of ruamel.yaml's constructor.
#[derive(Debug, Clone, Copy)]
enum Fill {
    Seq,
    Map,
    Set,
    Omap,
    Pairs,
}

pub(crate) struct Composer<'a> {
    buf: &'a [char],
    nodes: Vec<Node>,
    anchors: HashMap<String, usize>,
    depth: usize,
    version: (u64, u64),
    objects: Vec<Data>,
    /// The objects constructed for nodes.
    constructed: HashMap<usize, Obj>,
    /// The nodes being constructed.
    recursive: HashSet<usize>,
    /// Whether collections are filled in as they're constructed.
    deep: bool,
    /// The collections to fill in later.
    generators: Vec<(usize, Obj, Fill)>,
    /// `.nan`, which ruamel.yaml constructs as one object.
    nan: Option<Obj>,
}

fn recursion_error() -> Error {
    Error::new("RecursionError", "maximum recursion depth exceeded")
}

impl<'a> Composer<'a> {
    pub fn new(buf: &'a [char]) -> Composer<'a> {
        Composer {
            buf,
            nodes: Vec::new(),
            anchors: HashMap::new(),
            depth: 0,
            version: (1, 2),
            objects: Vec::new(),
            constructed: HashMap::new(),
            recursive: HashSet::new(),
            deep: false,
            generators: Vec::new(),
            nan: None,
        }
    }

    fn composer_error(&self, problem: &str, mark: Mark) -> Error {
        Marked::problem(problem, mark).error("ComposerError", self.buf)
    }

    /// The root node of the stream's single document, if there is one.
    pub fn single_node(&mut self, parser: &mut Parser) -> Result<Option<usize>> {
        parser.get_event()?; // stream start
        let is_end = |k: &EventKind| *k == EventKind::StreamEnd;
        let mut document = None;
        if !parser.check(is_end)? {
            document = Some(self.compose_document(parser)?);
        }
        if !parser.check(is_end)? {
            let event = parser.get_event()?.expect("an event");
            let start = document.map_or(event.start, |d| self.nodes[d].start);
            return Err(Marked {
                context: Some("expected a single document in the stream"),
                context_mark: Some(start),
                problem: Some("but found another document"),
                problem_mark: Some(event.start),
                note: None,
            }
            .error("ComposerError", self.buf));
        }
        parser.get_event()?;
        Ok(document)
    }

    fn compose_document(&mut self, parser: &mut Parser) -> Result<usize> {
        self.anchors.clear();
        parser.get_event()?; // document start
        let node = self.compose_node(parser)?;
        parser.get_event()?; // document end
        Ok(node)
    }

    fn compose_node(&mut self, parser: &mut Parser) -> Result<usize> {
        let event = parser.peek_event()?.expect("an event").clone();
        if let EventKind::Alias(alias) = &event.kind {
            parser.get_event()?;
            return match self.anchors.get(alias) {
                Some(&n) => Ok(n),
                None => Err(self.composer_error(
                    &format!("found undefined alias {}", py::repr(alias)),
                    event.start,
                )),
            };
        }
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(recursion_error());
        }
        let node = match event.kind {
            EventKind::Scalar {
                anchor,
                tag,
                implicit,
                value,
            } => {
                parser.get_event()?;
                let tag = match tag {
                    Some(t) if t != "!" => t,
                    _ => self.resolve_scalar(parser, &value, implicit)?,
                };
                self.add(tag, NodeKind::Scalar(value), event.start, anchor)
            }
            EventKind::SequenceStart { anchor, tag } => {
                parser.get_event()?;
                let tag = tag.filter(|t| t != "!").unwrap_or_else(|| yaml_tag("seq"));
                let node = self.add(tag, NodeKind::Seq(Vec::new()), event.start, anchor);
                while !parser.check(|k| *k == EventKind::SequenceEnd)? {
                    let item = self.compose_node(parser)?;
                    if let NodeKind::Seq(items) = &mut self.nodes[node].kind {
                        items.push(item);
                    }
                }
                parser.get_event()?;
                node
            }
            EventKind::MappingStart { anchor, tag } => {
                parser.get_event()?;
                let tag = tag.filter(|t| t != "!").unwrap_or_else(|| yaml_tag("map"));
                let node = self.add(tag, NodeKind::Map(Vec::new()), event.start, anchor);
                while !parser.check(|k| *k == EventKind::MappingEnd)? {
                    let key = self.compose_node(parser)?;
                    let value = self.compose_node(parser)?;
                    if let NodeKind::Map(items) = &mut self.nodes[node].kind {
                        items.push((key, value));
                    }
                }
                parser.get_event()?;
                node
            }
            other => unreachable!("unexpected event {other:?}"),
        };
        self.depth -= 1;
        Ok(node)
    }

    fn add(&mut self, tag: String, kind: NodeKind, start: Mark, anchor: Option<String>) -> usize {
        let id = self.nodes.len();
        self.nodes.push(Node {
            tag,
            kind,
            start,
            anchor: anchor.clone(),
            merge: None,
        });
        if let Some(a) = anchor {
            self.anchors.insert(a, id);
        }
        id
    }

    /// The `repr()` of a node: as ruamel.yaml shows a collection where it expects
    /// a scalar.
    fn node_repr(&self, id: usize, active: &mut Vec<usize>) -> String {
        let node = &self.nodes[id];
        let value = match &node.kind {
            NodeKind::Scalar(v) => py::repr(v),
            // its list of items, which shows inside itself as [...]
            _ if active.contains(&id) => "[...]".to_string(),
            NodeKind::Seq(items) => {
                active.push(id);
                let items: Vec<String> = items.iter().map(|&i| self.node_repr(i, active)).collect();
                active.pop();
                format!("[{}]", items.join(", "))
            }
            NodeKind::Map(items) => {
                active.push(id);
                let items: Vec<String> = items
                    .iter()
                    .map(|&(k, v)| {
                        format!(
                            "({}, {})",
                            self.node_repr(k, active),
                            self.node_repr(v, active)
                        )
                    })
                    .collect();
                active.pop();
                format!("[{}]", items.join(", "))
            }
        };
        let class = match node.kind {
            NodeKind::Scalar(_) => "ScalarNode",
            NodeKind::Seq(_) => "SequenceNode",
            NodeKind::Map(_) => "MappingNode",
        };
        match &node.anchor {
            Some(a) => format!(
                "{class}(tag={}, anchor={}, value={value})",
                py::repr(&node.tag),
                py::repr(a)
            ),
            None => format!("{class}(tag={}, value={value})", py::repr(&node.tag)),
        }
    }

    /// The tag of a scalar without one (`VersionedResolver.resolve`), by the
    /// version of the last `%YAML` directive scanned.
    fn resolve_scalar(
        &self,
        parser: &Parser,
        value: &str,
        implicit: (bool, bool),
    ) -> Result<String> {
        let version = parser.processing_version();
        if implicit.0 {
            if version != (1, 1) && version != (1, 2) {
                // a directive scanned looking past the document's end (the parser
                // rejects it at the next document)
                return Err(Error::new("KeyError", parser.version_repr()));
            }
            let first = value.chars().next();
            for (name, re) in resolvers(version == (1, 1)) {
                let candidate =
                    first.is_some_and(|c| re.first.contains(c)) || (first.is_none() && re.empty);
                if candidate && re.matches(value) {
                    return Ok(yaml_tag(name));
                }
            }
        }
        Ok(yaml_tag("str"))
    }

    // the constructor

    /// `construct_document`: construct the root, and fill in the collections
    /// constructed empty, level by level.
    pub fn construct_document(&mut self, root: usize, parser: &Parser) -> Result<Yaml> {
        self.version = parser.processing_version();
        self.depth = 0;
        let root = self.construct_object(root, false)?;
        while !self.generators.is_empty() {
            for (node, obj, fill) in std::mem::take(&mut self.generators) {
                self.fill(node, obj, fill)?;
            }
        }
        Ok(Yaml {
            objects: std::mem::take(&mut self.objects),
            root,
        })
    }

    /// A document without a node: `None`.
    pub fn empty_document(&mut self) -> Yaml {
        let root = self.new_object(Data::None);
        Yaml {
            objects: std::mem::take(&mut self.objects),
            root,
        }
    }

    fn new_object(&mut self, data: Data) -> Obj {
        self.objects.push(data);
        Obj(self.objects.len() - 1)
    }

    fn construct_object(&mut self, id: usize, deep: bool) -> Result<Obj> {
        if let Some(&obj) = self.constructed.get(&id) {
            return Ok(obj);
        }
        let old_deep = self.deep;
        if deep {
            self.deep = true;
        }
        if self.recursive.contains(&id) {
            // a collection being filled in under a mapping key contains itself
            // (and ruamel.yaml leaves `deep` set)
            return Ok(self.new_object(Data::None));
        }
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(recursion_error());
        }
        self.recursive.insert(id);
        let obj = self.construct_non_recursive(id)?;
        self.constructed.insert(id, obj);
        self.recursive.remove(&id);
        self.depth -= 1;
        if deep {
            self.deep = old_deep;
        }
        Ok(obj)
    }

    fn constructor_error(
        &self,
        context: Option<&str>,
        context_mark: Option<Mark>,
        problem: &str,
        mark: Mark,
    ) -> Error {
        Marked {
            context,
            context_mark,
            problem: Some(problem),
            problem_mark: Some(mark),
            note: None,
        }
        .error("ConstructorError", self.buf)
    }

    fn construct_non_recursive(&mut self, id: usize) -> Result<Obj> {
        let tag = self.nodes[id].tag.clone();
        let Some(name) = tag.strip_prefix(TAG) else {
            return Err(self.undefined(id));
        };
        let (empty, fill) = match name {
            "null" => {
                self.construct_scalar(id)?;
                return Ok(self.new_object(Data::None));
            }
            "bool" => {
                let value = self.construct_scalar(id)?.to_lowercase();
                let b = match value.as_str() {
                    "yes" | "y" | "true" | "on" => true,
                    "no" | "n" | "false" | "off" => false,
                    _ => return Err(Error::new("KeyError", py::repr(&value))),
                };
                return Ok(self.new_object(Data::Bool(b)));
            }
            "int" => {
                let data = self.construct_int(id)?;
                return Ok(self.new_object(data));
            }
            "float" => {
                let Some(x) = self.construct_float(id)? else {
                    // .nan
                    if let Some(nan) = self.nan {
                        return Ok(nan);
                    }
                    let nan = self.new_object(Data::Float(f64::NAN));
                    self.nan = Some(nan);
                    return Ok(nan);
                };
                return Ok(self.new_object(Data::Float(x)));
            }
            "binary" => {
                let data = self.construct_binary(id)?;
                return Ok(self.new_object(data));
            }
            "timestamp" => {
                let data = self.construct_timestamp(id)?;
                return Ok(self.new_object(data));
            }
            "str" => {
                let s = self.construct_scalar(id)?;
                return Ok(self.new_object(Data::Str(s)));
            }
            "seq" => (Data::List(Vec::new()), Fill::Seq),
            "map" => (Data::Dict(Vec::new()), Fill::Map),
            "set" => (Data::Set(Vec::new()), Fill::Set),
            "omap" => (Data::OrderedDict(Vec::new()), Fill::Omap),
            "pairs" => (Data::List(Vec::new()), Fill::Pairs),
            _ => return Err(self.undefined(id)),
        };
        let obj = self.new_object(empty);
        if self.deep {
            self.fill(id, obj, fill)?;
        } else {
            self.generators.push((id, obj, fill));
        }
        Ok(obj)
    }

    /// The rest of a generator constructor: fill in the collection.
    fn fill(&mut self, id: usize, obj: Obj, fill: Fill) -> Result<()> {
        match fill {
            Fill::Seq => {
                let NodeKind::Seq(children) = self.nodes[id].kind.clone() else {
                    let node = &self.nodes[id];
                    return Err(self.constructor_error(
                        None,
                        None,
                        &format!("expected a sequence node, but found {}", node.id()),
                        node.start,
                    ));
                };
                let mut items = Vec::with_capacity(children.len());
                for child in children {
                    items.push(self.construct_object(child, false)?);
                }
                if let Data::List(v) = &mut self.objects[obj.0] {
                    v.extend(items);
                }
            }
            Fill::Map | Fill::Set => {
                let mapping = self.construct_mapping(id)?;
                match &mut self.objects[obj.0] {
                    Data::Dict(m) => m.extend(mapping),
                    Data::Set(s) => s.extend(mapping.into_iter().map(|(k, _)| k)),
                    _ => {}
                }
            }
            Fill::Omap | Fill::Pairs => self.fill_pairs(id, obj, matches!(fill, Fill::Omap))?,
        }
        Ok(())
    }

    fn undefined(&self, id: usize) -> Error {
        let node = &self.nodes[id];
        self.constructor_error(
            None,
            None,
            &format!(
                "could not determine a constructor for the tag {}",
                py::repr(&node.tag)
            ),
            node.start,
        )
    }

    /// `SafeConstructor.construct_scalar`.
    fn construct_scalar(&self, id: usize) -> Result<String> {
        let node = &self.nodes[id];
        match &node.kind {
            NodeKind::Scalar(v) => Ok(v.clone()),
            NodeKind::Map(items) => {
                for &(k, v) in items {
                    if self.nodes[k].tag == yaml_tag("value") {
                        return self.construct_scalar(v);
                    }
                }
                Err(self.not_scalar(id))
            }
            NodeKind::Seq(_) => Err(self.not_scalar(id)),
        }
    }

    fn not_scalar(&self, id: usize) -> Error {
        let node = &self.nodes[id];
        self.constructor_error(
            None,
            None,
            &format!("expected a scalar node, but found {}", node.id()),
            node.start,
        )
    }

    fn construct_int(&self, id: usize) -> Result<Data> {
        let value = self.construct_scalar(id)?.replace('_', "");
        let index_error = || Error::new("IndexError", "string index out of range");
        let first = value.chars().next().ok_or_else(index_error)?;
        let negative = first == '-';
        let s = if first == '+' || first == '-' {
            &value[1..]
        } else {
            &value[..]
        };
        let v11 = self.version == (1, 1);
        let n = if s == "0" {
            Int::Small(0)
        } else if let Some(rest) = s.strip_prefix("0b") {
            int_literal(rest, 2)?
        } else if let Some(rest) = s.strip_prefix("0x") {
            int_literal(rest, 16)?
        } else if let Some(rest) = s.strip_prefix("0o") {
            int_literal(rest, 8)?
        } else if v11 && s.chars().next().ok_or_else(index_error)? == '0' {
            int_literal(s, 8)?
        } else if v11 && s.contains(':') {
            let mut total: i128 = 0;
            for part in s.split(':') {
                let Int::Small(d) = int_literal(part, 10)? else {
                    return Err(Error::new("OverflowError", py::INT_OVERFLOW));
                };
                total = total
                    .checked_mul(60)
                    .and_then(|t| t.checked_add(d as i128))
                    .ok_or_else(|| Error::new("OverflowError", py::INT_OVERFLOW))?;
            }
            Int::from_magnitude(total < 0, total.unsigned_abs().to_string())
        } else {
            int_literal(s, 10)?
        };
        Ok(Data::Int(if negative { n.negate() } else { n }))
    }

    /// The float, or `None` for `.nan`, which ruamel.yaml constructs as one object.
    fn construct_float(&self, id: usize) -> Result<Option<f64>> {
        let value = self.construct_scalar(id)?.replace('_', "").to_lowercase();
        let first = value
            .chars()
            .next()
            .ok_or_else(|| Error::new("IndexError", "string index out of range"))?;
        let sign = if first == '-' { -1.0 } else { 1.0 };
        let s = if first == '+' || first == '-' {
            &value[1..]
        } else {
            &value[..]
        };
        let float = |s: &str| py::parse_float(s).map_err(|m| Error::new("ValueError", m));
        if s == ".inf" {
            return Ok(Some(sign * f64::INFINITY));
        }
        if s == ".nan" {
            return Ok(None);
        }
        if self.version != (1, 2) && s.contains(':') {
            let mut total = 0.0;
            for part in s.split(':') {
                total = total * 60.0 + float(part)?;
            }
            return Ok(Some(sign * total));
        }
        Ok(Some(sign * float(s)?))
    }

    fn construct_binary(&self, id: usize) -> Result<Data> {
        let value = self.construct_scalar(id)?;
        let start = self.nodes[id].start;
        if let Some((i, c)) = value.chars().enumerate().find(|(_, c)| !c.is_ascii()) {
            // UnicodeEncodeError's message
            let c = match c as u32 {
                n @ ..=0xff => format!("\\x{n:02x}"),
                n @ ..=0xffff => format!("\\u{n:04x}"),
                n => format!("\\U{n:08x}"),
            };
            return Err(self.constructor_error(
                None,
                None,
                &format!(
                    "failed to convert base64 data into ascii: 'ascii' codec can't encode character '{c}' in position {i}: ordinal not in range(128)",
                ),
                start,
            ));
        }
        base64_decode(&value).map(Data::Bytes).map_err(|e| {
            self.constructor_error(
                None,
                None,
                &format!("failed to decode base64 data: {e}"),
                start,
            )
        })
    }

    fn construct_timestamp(&self, id: usize) -> Result<Data> {
        let node = &self.nodes[id];
        let NodeKind::Scalar(value) = &node.kind else {
            // (the regex can't match the list of items)
            let mut items = self.node_repr(id, &mut Vec::new());
            items = items[items.find("value=").unwrap() + 6..items.len() - 1].to_string();
            return Err(self.constructor_error(
                None,
                None,
                &format!("failed to construct timestamp from \"{items}\""),
                node.start,
            ));
        };
        let re = timestamp_regex();
        let mut caps = re.create_captures();
        re.search_captures(
            &Input::new(value.as_str()).anchored(Anchored::Yes),
            &mut caps,
        );
        if !caps.is_match() {
            return Err(self.constructor_error(
                None,
                None,
                &format!("failed to construct timestamp from \"{value}\""),
                node.start,
            ));
        }
        let group = |name: &str| caps.get_group_by_name(name).map(|s| &value[s.range()]);
        let num = |name: &str| group(name).map(|s| s.parse::<i64>().unwrap_or(0));
        create_timestamp(
            num("year").unwrap_or(0),
            num("month").unwrap_or(0),
            num("day").unwrap_or(0),
            num("hour"),
            num("minute").unwrap_or(0),
            num("second").unwrap_or(0),
            group("fraction"),
            group("tz"),
            group("tz_sign"),
            num("tz_hour").unwrap_or(0),
            num("tz_minute").unwrap_or(0),
        )
        .map(Data::Timestamp)
    }

    /// The rest of `construct_yaml_omap` or `construct_yaml_pairs`.
    fn fill_pairs(&mut self, id: usize, obj: Obj, omap: bool) -> Result<()> {
        let context = if omap {
            "while constructing an ordered map"
        } else {
            "while constructing pairs"
        };
        let node = self.nodes[id].clone();
        let NodeKind::Seq(items) = &node.kind else {
            return Err(self.constructor_error(
                Some(context),
                Some(node.start),
                &format!("expected a sequence, but found {}", node.id()),
                node.start,
            ));
        };
        for &sub in items {
            let subnode = self.nodes[sub].clone();
            let NodeKind::Map(entries) = &subnode.kind else {
                return Err(self.constructor_error(
                    Some(context),
                    Some(node.start),
                    &format!("expected a mapping of length 1, but found {}", subnode.id()),
                    subnode.start,
                ));
            };
            if entries.len() != 1 {
                return Err(self.constructor_error(
                    Some(context),
                    Some(node.start),
                    &format!(
                        "expected a single mapping item, but found {} items",
                        entries.len()
                    ),
                    subnode.start,
                ));
            }
            let (k, v) = entries[0];
            let key = self.construct_object(k, false)?;
            if omap {
                // assert key not in omap
                py_hash(&self.objects, key)?;
                if let Data::OrderedDict(m) = &self.objects[obj.0]
                    && dict_find(&self.objects, m, key).is_some()
                {
                    return Err(Error::new("AssertionError", ""));
                }
            }
            let value = self.construct_object(v, false)?;
            if omap {
                let found = match &self.objects[obj.0] {
                    Data::OrderedDict(m) => dict_find(&self.objects, m, key),
                    _ => None,
                };
                if let Data::OrderedDict(m) = &mut self.objects[obj.0] {
                    match found {
                        Some(i) => m[i].1 = value,
                        None => m.push((key, value)),
                    }
                }
            } else {
                let pair = self.new_object(Data::Tuple(vec![key, value]));
                if let Data::List(v) = &mut self.objects[obj.0] {
                    v.push(pair);
                }
            }
        }
        Ok(())
    }

    /// `SafeConstructor.flatten_mapping`: move the items of `<<` keys' mappings
    /// to the front of the mapping.
    fn flatten_mapping(&mut self, id: usize) -> Result<()> {
        let items = |nodes: &[Node]| match &nodes[id].kind {
            NodeKind::Map(items) => items.clone(),
            _ => Vec::new(),
        };
        let item = |nodes: &[Node], index: usize| match &nodes[id].kind {
            NodeKind::Map(items) => items.get(index).copied(),
            _ => None,
        };
        let mut merge: Vec<(usize, usize)> = Vec::new();
        let mut index = 0;
        // (as in ruamel.yaml, the node's items are read afresh each time, since
        // flattening a mapping merged in may change them, if it's this one)
        while let Some((key, value)) = item(&self.nodes, index) {
            if self.nodes[key].tag != yaml_tag("merge") {
                if self.nodes[key].tag == yaml_tag("value") {
                    self.nodes[key].tag = yaml_tag("str");
                }
                index += 1;
                continue;
            }
            if !merge.is_empty() {
                return Err(Marked {
                    context: Some("while constructing a mapping"),
                    context_mark: Some(self.nodes[id].start),
                    problem: Some("found duplicate merge key \"<<\""),
                    problem_mark: Some(self.nodes[key].start),
                    note: Some(
                        "Duplicate merge keys are never allowed, not even when\n\
                         `.allow_duplicate_keys` is set to True\n",
                    ),
                }
                .error("DuplicateKeyError", self.buf));
            }
            if let NodeKind::Map(items) = &mut self.nodes[id].kind {
                items.remove(index);
            }
            match self.nodes[value].kind.clone() {
                NodeKind::Map(_) => {
                    self.flatten_mapping(value)?;
                    if let NodeKind::Map(v) = &self.nodes[value].kind {
                        merge.extend(v.iter().copied());
                    }
                }
                NodeKind::Seq(subnodes) => {
                    let mut submerge = Vec::new();
                    for sub in subnodes {
                        if !matches!(self.nodes[sub].kind, NodeKind::Map(_)) {
                            return Err(self.constructor_error(
                                Some("while constructing a mapping"),
                                Some(self.nodes[id].start),
                                &format!(
                                    "expected a mapping for merging, but found {}",
                                    self.nodes[sub].id()
                                ),
                                self.nodes[sub].start,
                            ));
                        }
                        self.flatten_mapping(sub)?;
                        if let NodeKind::Map(v) = &self.nodes[sub].kind {
                            submerge.push(v.clone());
                        }
                    }
                    for v in submerge.into_iter().rev() {
                        merge.extend(v);
                    }
                }
                NodeKind::Scalar(_) => {
                    return Err(self.constructor_error(
                        Some("while constructing a mapping"),
                        Some(self.nodes[id].start),
                        &format!(
                            "expected a mapping or list of mappings for merging, but found {}",
                            self.nodes[value].id()
                        ),
                        self.nodes[value].start,
                    ));
                }
            }
        }
        if !merge.is_empty() {
            let mut all = merge.clone();
            all.extend(items(&self.nodes));
            self.nodes[id].merge = Some(merge);
            self.nodes[id].kind = NodeKind::Map(all);
        }
        Ok(())
    }

    /// `SafeConstructor.construct_mapping`: the dict's items.
    fn construct_mapping(&mut self, id: usize) -> Result<Vec<(Obj, Obj)>> {
        self.flatten_mapping(id)?;
        let node = self.nodes[id].clone();
        let NodeKind::Map(items) = &node.kind else {
            return Err(self.constructor_error(
                None,
                None,
                &format!("expected a mapping node, but found {}", node.id()),
                node.start,
            ));
        };
        let todo: Vec<(&[(usize, usize)], bool)> = match &node.merge {
            Some(merge) => vec![(merge, false), (items, false)],
            None => vec![(items, true)],
        };
        let mut total: Vec<(Obj, Obj)> = Vec::new();
        let mut total_keys = KeyIndex::default();
        for (values, check) in todo {
            let mut mapping: Vec<(Obj, Obj)> = Vec::new();
            let mut keys = KeyIndex::default();
            for &(key_node, value_node) in values {
                let mut key = self.construct_object(key_node, true)?;
                if let Data::List(v) = &self.objects[key.0] {
                    // lists are not hashable, but tuples are
                    let tuple = Data::Tuple(v.clone());
                    key = self.new_object(tuple);
                }
                if matches!(
                    self.objects[key.0],
                    Data::Dict(_) | Data::OrderedDict(_) | Data::Set(_)
                ) {
                    return Err(self.constructor_error(
                        Some("while constructing a mapping"),
                        Some(node.start),
                        "found unhashable key",
                        self.nodes[key_node].start,
                    ));
                }
                let value = self.construct_object(value_node, false)?;
                py_hash(&self.objects, key)?;
                let found = keys.find(&self.objects, &mapping, key);
                match found {
                    Some(i) if check => {
                        let problem = format!(
                            "found duplicate key \"{}\" with value \"{}\" (original value: \"{}\")",
                            py_str(&self.objects, key),
                            py_str(&self.objects, value),
                            py_str(&self.objects, mapping[i].1),
                        );
                        return Err(Marked {
                            context: Some("while constructing a mapping"),
                            context_mark: Some(node.start),
                            problem: Some(&problem),
                            problem_mark: Some(self.nodes[key_node].start),
                            note: Some(
                                "\nTo suppress this check see:\n    \
                                 https://yaml.dev/doc/ruamel.yaml/api/#Duplicate_keys\n",
                            ),
                        }
                        .error("DuplicateKeyError", self.buf));
                    }
                    Some(i) => mapping[i].1 = value,
                    None => {
                        keys.add(&self.objects, key, mapping.len());
                        mapping.push((key, value));
                    }
                }
            }
            for (k, v) in mapping {
                match total_keys.find(&self.objects, &total, k) {
                    Some(i) => total[i].1 = v,
                    None => {
                        total_keys.add(&self.objects, k, total.len());
                        total.push((k, v));
                    }
                }
            }
        }
        Ok(total)
    }
}

/// Python's `int(s, base)` (for the bases ruamel.yaml uses).
fn int_literal(s: &str, base: u32) -> Result<Int> {
    let fail = || {
        Error::new(
            "ValueError",
            format!(
                "invalid literal for int() with base {base}: {}",
                py::repr(s)
            ),
        )
    };
    let t = py::strip(s);
    let (negative, mut body) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let prefix = match base {
        2 => Some(["0b", "0B"]),
        8 => Some(["0o", "0O"]),
        16 => Some(["0x", "0X"]),
        _ => None,
    };
    if let Some(p) = prefix.and_then(|ps| ps.into_iter().find(|p| body.starts_with(p))) {
        body = &body[p.len()..];
        // an underscore may follow the prefix
        body = body.strip_prefix('_').unwrap_or(body);
    }
    let mut digits = Vec::new();
    let mut prev_digit = false;
    for c in body.chars() {
        if c == '_' && prev_digit {
            prev_digit = false;
            continue;
        }
        let d = match py::decimal(c) {
            Some(d) => d,
            None => c
                .to_digit(36)
                .filter(|_| c.is_ascii_alphabetic())
                .ok_or_else(fail)?,
        };
        if d >= base {
            return Err(fail());
        }
        digits.push(d);
        prev_digit = true;
    }
    if digits.is_empty() || !prev_digit {
        return Err(fail());
    }
    let n = magnitude(&digits, base);
    Ok(Int::from_magnitude(negative && n != "0", n))
}

/// The decimal digits (without leading zeros) of a number in another base.
fn magnitude(digits: &[u32], base: u32) -> String {
    // little-endian limbs of 10^9
    let mut limbs: Vec<u64> = vec![0];
    for &d in digits {
        let mut carry = d as u64;
        for limb in limbs.iter_mut() {
            let v = *limb * base as u64 + carry;
            *limb = v % 1_000_000_000;
            carry = v / 1_000_000_000;
        }
        if carry > 0 {
            limbs.push(carry);
        }
    }
    let mut out = limbs.last().unwrap().to_string();
    for limb in limbs.iter().rev().skip(1) {
        out.push_str(&format!("{limb:09}"));
    }
    out
}

/// `base64.decodebytes` (binascii's `a2b_base64`, not strict).
fn base64_decode(s: &str) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut quad_pos = 0;
    let mut left: u32 = 0;
    let mut pads = 0;
    for c in s.bytes() {
        if c == b'=' {
            pads += 1;
            if quad_pos >= 2 && quad_pos + pads >= 4 {
                return Ok(out);
            }
            continue;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        } as u32;
        pads = 0;
        match quad_pos {
            0 => {
                quad_pos = 1;
                left = v;
            }
            1 => {
                quad_pos = 2;
                out.push(((left << 2) | (v >> 4)) as u8);
                left = v & 0x0f;
            }
            2 => {
                quad_pos = 3;
                out.push(((left << 4) | (v >> 2)) as u8);
                left = v & 0x03;
            }
            _ => {
                quad_pos = 0;
                out.push(((left << 6) | v) as u8);
                left = 0;
            }
        }
    }
    match quad_pos {
        0 => Ok(out),
        1 => Err(format!(
            "Invalid base64-encoded string: number of data characters ({}) cannot be 1 more than a multiple of 4",
            out.len() / 3 * 4 + 1
        )),
        _ => Err("Incorrect padding".into()),
    }
}

/// ruamel.yaml's `create_timestamp`, with `datetime`'s checks.
#[allow(clippy::too_many_arguments)]
fn create_timestamp(
    year: i64,
    month: i64,
    day: i64,
    hour: Option<i64>,
    minute: i64,
    second: i64,
    fraction: Option<&str>,
    tz: Option<&str>,
    tz_sign: Option<&str>,
    tz_hour: i64,
    tz_minute: i64,
) -> Result<Timestamp> {
    let value_error = |m: &str| Error::new("ValueError", m);
    let check_date = || {
        if !(1..=9999).contains(&year) {
            return Err(value_error(&format!("year {year} is out of range")));
        }
        if !(1..=12).contains(&month) {
            return Err(value_error("month must be in 1..12"));
        }
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let days = [
            31,
            if leap { 29 } else { 28 },
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ][month as usize - 1];
        if !(1..=days).contains(&day) {
            return Err(value_error("day is out of range for month"));
        }
        Ok(())
    };
    let Some(hour) = hour else {
        check_date()?;
        return Ok(Timestamp {
            year,
            month,
            day,
            time: None,
        });
    };
    let mut micro = 0;
    let mut over = false;
    if let Some(f) = fraction.filter(|f| !f.is_empty()) {
        let mut s: String = f.chars().take(6).collect();
        while s.len() < 6 {
            s.push('0');
        }
        let mut frac: i64 = s.parse().unwrap_or(0);
        if f.len() > 6 && f.as_bytes()[6] > b'4' {
            frac += 1;
        }
        if frac > 999_999 {
            over = true;
        } else {
            micro = frac;
        }
    }
    // datetime.timezone(offset, name=tz), before datetime.datetime(...)
    let zone = match (tz_sign, tz) {
        (Some(sign), Some(name)) => {
            let m = tz_hour * 60 + tz_minute;
            let m = if sign == "-" { -m } else { m };
            if m.abs() >= 24 * 60 {
                return Err(value_error(&format!(
                    "offset must be a timedelta strictly between -timedelta(hours=24) and \
                     timedelta(hours=24), not datetime.timedelta({}).",
                    timedelta_args(m * 60)
                )));
            }
            Some((m, name.to_string()))
        }
        (None, Some("Z")) => Some((0, "Z".to_string())),
        _ => None,
    };
    check_date()?;
    if !(0..24).contains(&hour) {
        return Err(value_error("hour must be in 0..23"));
    }
    if !(0..60).contains(&minute) {
        return Err(value_error("minute must be in 0..59"));
    }
    if !(0..60).contains(&second) {
        return Err(value_error("second must be in 0..59"));
    }
    let mut t = Timestamp {
        year,
        month,
        day,
        time: Some(Time {
            hour,
            minute,
            second,
            microsecond: micro,
            zone,
        }),
    };
    if over {
        // a fraction rounded up to a whole second: ruamel.yaml adds the second
        t = add_second(t)?;
    }
    Ok(t)
}

/// The arguments `repr()` shows for a `datetime.timedelta` of whole seconds.
fn timedelta_args(seconds: i64) -> String {
    match (seconds.div_euclid(86400), seconds.rem_euclid(86400)) {
        (0, 0) => "0".to_string(),
        (0, s) => format!("seconds={s}"),
        (d, 0) => format!("days={d}"),
        (d, s) => format!("days={d}, seconds={s}"),
    }
}

fn add_second(mut t: Timestamp) -> Result<Timestamp> {
    let time = t.time.as_mut().unwrap();
    time.second += 1;
    if time.second == 60 {
        time.second = 0;
        time.minute += 1;
        if time.minute == 60 {
            time.minute = 0;
            time.hour += 1;
            if time.hour == 24 {
                time.hour = 0;
                let leap = t.year % 4 == 0 && (t.year % 100 != 0 || t.year % 400 == 0);
                let days = [
                    31,
                    if leap { 29 } else { 28 },
                    31,
                    30,
                    31,
                    30,
                    31,
                    31,
                    30,
                    31,
                    30,
                    31,
                ][t.month as usize - 1];
                t.day += 1;
                if t.day > days {
                    t.day = 1;
                    t.month += 1;
                    if t.month > 12 {
                        t.month = 1;
                        t.year += 1;
                        if t.year > 9999 {
                            return Err(Error::new("OverflowError", "date value out of range"));
                        }
                    }
                }
            }
        }
    }
    Ok(t)
}

// the resolver

struct Resolver {
    /// The first characters of the values it may match (and whether "" may).
    first: &'static str,
    empty: bool,
    re: Regex,
}

impl Resolver {
    fn new(first: &'static str, empty: bool, pattern: &str) -> Resolver {
        // Python's `re.match` with `^...$`: `$` also matches before a final newline
        let re = Regex::builder()
            .syntax(syntax::Config::new().unicode(true).utf8(true))
            .build(&format!(r"\A(?:{pattern})\n?\z"))
            .expect("a valid resolver pattern");
        Resolver { first, empty, re }
    }

    fn matches(&self, value: &str) -> bool {
        self.re.is_match(Input::new(value).anchored(Anchored::Yes))
    }
}

const FLOAT_START: &str = "-+0123456789.";
const INT_START: &str = "-+0123456789";
const DIGITS: &str = "0123456789";

/// ruamel.yaml's implicit resolvers for YAML 1.1 or 1.2, in order.
fn resolvers(v11: bool) -> &'static [(&'static str, Resolver)] {
    static V11: OnceLock<Vec<(&str, Resolver)>> = OnceLock::new();
    static V12: OnceLock<Vec<(&str, Resolver)>> = OnceLock::new();
    let common = || {
        vec![
            ("merge", Resolver::new("<", false, "<<")),
            ("null", Resolver::new("~nN", true, "~|null|Null|NULL|")),
            (
                "timestamp",
                Resolver::new(
                    DIGITS,
                    false,
                    "[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]\
                     |[0-9][0-9][0-9][0-9]-[0-9][0-9]?-[0-9][0-9]?\
                     (?:[Tt]|[ \\t]+)[0-9][0-9]?:[0-9][0-9]:[0-9][0-9](?:\\.[0-9]*)?\
                     (?:[ \\t]*(?:Z|[-+][0-9][0-9]?(?::[0-9][0-9])?))?",
                ),
            ),
            ("value", Resolver::new("=", false, "=")),
            ("yaml", Resolver::new("!&*", false, r"!|&|\*")),
        ]
    };
    if v11 {
        V11.get_or_init(|| {
            let mut v = vec![
                (
                    "bool",
                    Resolver::new(
                        "yYnNtTfFoO",
                        false,
                        "y|Y|yes|Yes|YES|n|N|no|No|NO|true|True|TRUE|false|False|FALSE|on|On|ON|off|Off|OFF",
                    ),
                ),
                (
                    "float",
                    Resolver::new(
                        FLOAT_START,
                        false,
                        r"[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+]?[0-9]+)?|[-+]?(?:[0-9][0-9_]*)(?:[eE][-+]?[0-9]+)|\.[0-9_]+(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN)",
                    ),
                ),
                (
                    "int",
                    Resolver::new(
                        INT_START,
                        false,
                        r"[-+]?0b[0-1_]+|[-+]?0?[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+",
                    ),
                ),
            ];
            v.extend(common());
            v
        })
    } else {
        V12.get_or_init(|| {
            let mut v = vec![
                ("bool", Resolver::new("tTfF", false, "true|True|TRUE|false|False|FALSE")),
                (
                    "float",
                    Resolver::new(
                        FLOAT_START,
                        false,
                        r"[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+]?[0-9]+)?|[-+]?(?:[0-9][0-9_]*)(?:[eE][-+]?[0-9]+)|[-+]?\.[0-9_]+(?:[eE][-+][0-9]+)?|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN)",
                    ),
                ),
                (
                    "int",
                    Resolver::new(
                        INT_START,
                        false,
                        r"[-+]?0b[0-1_]+|[-+]?0o?[0-7_]+|[-+]?[0-9_]+|[-+]?0x[0-9a-fA-F_]+",
                    ),
                ),
            ];
            v.extend(common());
            v
        })
    }
}

/// ruamel.yaml's `timestamp_regexp`, which constructs timestamps.
fn timestamp_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::builder()
            .syntax(syntax::Config::new().unicode(true).utf8(true))
            .build(
                r"\A(?P<year>[0-9][0-9][0-9][0-9])-(?P<month>[0-9][0-9]?)-(?P<day>[0-9][0-9]?)(?:((?P<t>[Tt])|[ \t]+)(?P<hour>[0-9][0-9]?):(?P<minute>[0-9][0-9]):(?P<second>[0-9][0-9])(?:\.(?P<fraction>[0-9]*))?(?:[ \t]*(?P<tz>Z|(?P<tz_sign>[-+])(?P<tz_hour>[0-9][0-9]?)(?::(?P<tz_minute>[0-9][0-9]))?))?)?\n?\z",
            )
            .expect("a valid timestamp pattern")
    })
}
