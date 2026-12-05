//! `Debug` for the messages that carry secrets (supporter-services spec 2
//! principle 6, threat model 9; found at J2): invitation secrets and URIs,
//! pairing proofs, join wraps, broker tickets, grants, service URLs with a
//! credential, channel secrets, enrolment tokens, `K_notify` and resume
//! tokens never appear in a `{:?}` or `{:#?}` of a [`ControlMsg`] (and so of a
//! [`crate::Message`]), whoever formats it.
//!
//! The wire is untouched: the field types stay what postcard encodes. The
//! `Debug` text is built from the message's `Serialize` implementation (the
//! derive, so a new kind is covered the day it is added) into a small tree
//! whose fields are replaced by `<redacted>` by name, and the tree is
//! printed with the standard builders, so the output reads as a derived
//! `Debug` (`Invitation { inv_id: [..], secret: <redacted>, .. }`) and
//! `{:#?}` works.
//!
//! Field names redacted wherever they appear: [`SECRET_FIELDS`]. A field
//! whose name is `url` or ends in `_url` is printed unless any string in it
//! contains `@` (a URL with userinfo, the credential of spec 1.5): then it
//! is redacted whole. `RelayEnroll.token` is redacted by its variant; a
//! value of type [`crate::token::TokenValue`] is
//! redacted wherever it appears. `SecretSet.value`, `PaneSend.bytes`,
//! `PaneCaptured.rows`, `PaneRows.rows` and `.tail`, `PaneRun.command`,
//! `PaneRan.output`, `PanePeeked.container`, `PaneInput.items`,
//! `PanePaste.text`, `NewSessionLayout2.preludes`, `PaneCaptured2.part`, `ScreenFrame.part`, `ClientEnv.vars`,
//! `RaiseView.token` and `RaiseAsked.token` are redacted by their variant.

use std::fmt;

use serde::Serialize;
use serde::ser;

use crate::msg::{BrokerRoute, ControlMsg, DialTarget, PairTarget, WatchGranted};

/// Field names whose value never appears in `Debug` output.
pub const SECRET_FIELDS: &[&str] = &[
    "secret",
    "uri",
    "proof",
    "wrap",
    "ticket",
    "grant",
    "k_notify",
    "resume_token",
    "recovery_code",
    "short_code",
];

/// A field (by variant and name) redacted only in that variant.
const SECRET_IN: &[(&str, &str)] = &[
    ("SecretSet", "value"),
    // A relay's enrolment token. A control token is redacted by its type
    // instead, so that a field that holds only a token's name
    // (`ControlInfo.token`) stays readable.
    ("RelayEnroll", "token"),
    // What a program typed into a pane and what it read from one: either
    // can hold a password.
    ("PaneSend", "bytes"),
    ("PaneCaptured", "rows"),
    ("PaneRows", "rows"),
    ("PaneRows", "tail"),
    ("PaneRun", "command"),
    ("PaneRan", "output"),
    // The screen of a pane, as a peek returns it.
    ("PanePeeked", "container"),
    // What a program types into a pane and reads from one, with keys and
    // colours.
    ("PaneInput", "items"),
    ("PanePaste", "text"),
    // A restored window's kept text.
    ("NewSessionLayout2", "preludes"),
    ("PaneCaptured2", "part"),
    ("ScreenFrame", "part"),
    // A window's whole environment: tokens and keys live there.
    ("ClientEnv", "vars"),
    // A desktop's activation token: whoever holds it may bring a window
    // to the front.
    ("RaiseView", "token"),
    ("RaiseAsked", "token"),
];

fn is_url_field(name: &str) -> bool {
    name == "url" || name.ends_with("_url")
}

/// The printable tree of a value.
enum Node {
    /// A primitive, already in its `Debug` form.
    Prim(String),
    /// A unit, unit struct or unit variant: its name.
    Unit(&'static str),
    /// `Some`, a newtype struct or variant, a tuple struct or variant, or a
    /// plain tuple (empty name).
    Tuple(&'static str, Vec<Node>),
    /// A struct or struct variant.
    Struct(&'static str, Vec<(&'static str, Node)>),
    /// A sequence.
    List(Vec<Node>),
    /// A map.
    Map(Vec<(Node, Node)>),
    /// A secret.
    Redacted,
}

impl Node {
    fn has_at(&self) -> bool {
        match self {
            Self::Prim(s) => s.contains('@'),
            Self::Unit(_) | Self::Redacted => false,
            Self::Tuple(_, v) | Self::List(v) => v.iter().any(Self::has_at),
            Self::Struct(_, v) => v.iter().any(|(_, n)| n.has_at()),
            Self::Map(v) => v.iter().any(|(k, n)| k.has_at() || n.has_at()),
        }
    }
}

impl fmt::Debug for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Prim(s) => f.write_str(s),
            Self::Unit(n) => f.write_str(n),
            Self::Redacted => f.write_str("<redacted>"),
            Self::Tuple(n, v) => {
                let mut t = f.debug_tuple(n);
                for x in v {
                    t.field(x);
                }
                t.finish()
            }
            Self::Struct(n, v) => {
                let mut s = f.debug_struct(n);
                for (k, x) in v {
                    s.field(k, x);
                }
                s.finish()
            }
            Self::List(v) => f.debug_list().entries(v).finish(),
            Self::Map(v) => f
                .debug_map()
                .entries(v.iter().map(|(k, x)| (k, x)))
                .finish(),
        }
    }
}

#[derive(Debug)]
struct Error;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not printable")
    }
}

impl std::error::Error for Error {}

impl ser::Error for Error {
    fn custom<T: fmt::Display>(_msg: T) -> Self {
        Self
    }
}

/// Builds the tree; `variant` is the enclosing struct variant's name (for
/// [`SECRET_IN`]).
#[derive(Clone, Copy)]
struct Tree {
    variant: &'static str,
}

fn node<T: Serialize + ?Sized>(v: &T, variant: &'static str) -> Result<Node, Error> {
    v.serialize(Tree { variant })
}

fn field<T: Serialize + ?Sized>(
    variant: &'static str,
    key: &'static str,
    v: &T,
) -> Result<Node, Error> {
    if SECRET_FIELDS.contains(&key) || SECRET_IN.contains(&(variant, key)) {
        return Ok(Node::Redacted);
    }
    let n = node(v, variant)?;
    if is_url_field(key) && n.has_at() {
        return Ok(Node::Redacted);
    }
    Ok(n)
}

struct Seq {
    variant: &'static str,
    name: &'static str,
    items: Vec<Node>,
    list: bool,
}

struct Fields {
    variant: &'static str,
    name: &'static str,
    fields: Vec<(&'static str, Node)>,
}

struct MapB {
    variant: &'static str,
    items: Vec<(Node, Node)>,
    key: Option<Node>,
}

macro_rules! prim {
    ($($f:ident: $t:ty),*) => {
        $(fn $f(self, v: $t) -> Result<Node, Error> { Ok(Node::Prim(format!("{v:?}"))) })*
    };
}

impl ser::Serializer for Tree {
    type Ok = Node;
    type Error = Error;
    type SerializeSeq = Seq;
    type SerializeTuple = Seq;
    type SerializeTupleStruct = Seq;
    type SerializeTupleVariant = Seq;
    type SerializeMap = MapB;
    type SerializeStruct = Fields;
    type SerializeStructVariant = Fields;

    prim!(serialize_bool: bool, serialize_i8: i8, serialize_i16: i16, serialize_i32: i32,
          serialize_i64: i64, serialize_i128: i128, serialize_u8: u8, serialize_u16: u16,
          serialize_u32: u32, serialize_u64: u64, serialize_u128: u128, serialize_f32: f32,
          serialize_f64: f64, serialize_char: char, serialize_str: &str, serialize_bytes: &[u8]);

    fn serialize_none(self) -> Result<Node, Error> {
        Ok(Node::Unit("None"))
    }
    fn serialize_some<T: Serialize + ?Sized>(self, v: &T) -> Result<Node, Error> {
        Ok(Node::Tuple("Some", vec![node(v, self.variant)?]))
    }
    fn serialize_unit(self) -> Result<Node, Error> {
        Ok(Node::Prim("()".into()))
    }
    fn serialize_unit_struct(self, name: &'static str) -> Result<Node, Error> {
        Ok(Node::Unit(name))
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _i: u32,
        variant: &'static str,
    ) -> Result<Node, Error> {
        Ok(Node::Unit(variant))
    }
    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        name: &'static str,
        v: &T,
    ) -> Result<Node, Error> {
        // A control token, whatever field holds it.
        if name == crate::token::TOKEN_TYPE_NAME {
            return Ok(Node::Redacted);
        }
        Ok(Node::Tuple(name, vec![node(v, self.variant)?]))
    }
    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _i: u32,
        variant: &'static str,
        v: &T,
    ) -> Result<Node, Error> {
        Ok(Node::Tuple(variant, vec![node(v, variant)?]))
    }
    fn serialize_seq(self, len: Option<usize>) -> Result<Seq, Error> {
        Ok(Seq {
            variant: self.variant,
            name: "",
            items: Vec::with_capacity(len.unwrap_or(0).min(64)),
            list: true,
        })
    }
    fn serialize_tuple(self, len: usize) -> Result<Seq, Error> {
        // Fixed arrays (`[u8; 16]`) arrive as tuples: printed as lists, as
        // their derived `Debug` is.
        Ok(Seq {
            variant: self.variant,
            name: "",
            items: Vec::with_capacity(len.min(64)),
            list: true,
        })
    }
    fn serialize_tuple_struct(self, name: &'static str, len: usize) -> Result<Seq, Error> {
        Ok(Seq {
            variant: self.variant,
            name,
            items: Vec::with_capacity(len.min(64)),
            list: false,
        })
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _i: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Seq, Error> {
        Ok(Seq {
            variant,
            name: variant,
            items: Vec::with_capacity(len.min(64)),
            list: false,
        })
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<MapB, Error> {
        Ok(MapB {
            variant: self.variant,
            items: Vec::new(),
            key: None,
        })
    }
    fn serialize_struct(self, name: &'static str, len: usize) -> Result<Fields, Error> {
        Ok(Fields {
            variant: self.variant,
            name,
            fields: Vec::with_capacity(len),
        })
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _i: u32,
        variant: &'static str,
        len: usize,
    ) -> Result<Fields, Error> {
        Ok(Fields {
            variant,
            name: variant,
            fields: Vec::with_capacity(len),
        })
    }
}

impl ser::SerializeSeq for Seq {
    type Ok = Node;
    type Error = Error;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<(), Error> {
        self.items.push(node(v, self.variant)?);
        Ok(())
    }
    fn end(self) -> Result<Node, Error> {
        Ok(if self.list {
            Node::List(self.items)
        } else {
            Node::Tuple(self.name, self.items)
        })
    }
}

impl ser::SerializeTuple for Seq {
    type Ok = Node;
    type Error = Error;
    fn serialize_element<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<(), Error> {
        ser::SerializeSeq::serialize_element(self, v)
    }
    fn end(self) -> Result<Node, Error> {
        ser::SerializeSeq::end(self)
    }
}

impl ser::SerializeTupleStruct for Seq {
    type Ok = Node;
    type Error = Error;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<(), Error> {
        ser::SerializeSeq::serialize_element(self, v)
    }
    fn end(self) -> Result<Node, Error> {
        ser::SerializeSeq::end(self)
    }
}

impl ser::SerializeTupleVariant for Seq {
    type Ok = Node;
    type Error = Error;
    fn serialize_field<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<(), Error> {
        ser::SerializeSeq::serialize_element(self, v)
    }
    fn end(self) -> Result<Node, Error> {
        ser::SerializeSeq::end(self)
    }
}

impl ser::SerializeMap for MapB {
    type Ok = Node;
    type Error = Error;
    fn serialize_key<T: Serialize + ?Sized>(&mut self, k: &T) -> Result<(), Error> {
        self.key = Some(node(k, self.variant)?);
        Ok(())
    }
    fn serialize_value<T: Serialize + ?Sized>(&mut self, v: &T) -> Result<(), Error> {
        let k = self.key.take().ok_or(Error)?;
        self.items.push((k, node(v, self.variant)?));
        Ok(())
    }
    fn end(self) -> Result<Node, Error> {
        Ok(Node::Map(self.items))
    }
}

impl ser::SerializeStruct for Fields {
    type Ok = Node;
    type Error = Error;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        self.fields.push((key, field(self.variant, key, v)?));
        Ok(())
    }
    fn end(self) -> Result<Node, Error> {
        Ok(Node::Struct(self.name, self.fields))
    }
}

impl ser::SerializeStructVariant for Fields {
    type Ok = Node;
    type Error = Error;
    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        v: &T,
    ) -> Result<(), Error> {
        ser::SerializeStruct::serialize_field(self, key, v)
    }
    fn end(self) -> Result<Node, Error> {
        ser::SerializeStruct::end(self)
    }
}

/// Writes `v`'s redacted `Debug` form.
fn redacted_debug<T: Serialize>(v: &T, what: &str, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match node(v, "") {
        Ok(n) => fmt::Debug::fmt(&n, f),
        Err(_) => write!(f, "{what}(<not printable>)"),
    }
}

impl fmt::Debug for ControlMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted_debug(self, "ControlMsg", f)
    }
}

impl fmt::Debug for BrokerRoute {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted_debug(self, "BrokerRoute", f)
    }
}

impl fmt::Debug for DialTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted_debug(self, "DialTarget", f)
    }
}

impl fmt::Debug for WatchGranted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted_debug(self, "WatchGranted", f)
    }
}

impl fmt::Debug for PairTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        redacted_debug(self, "PairTarget", f)
    }
}
