// Copyright 2019-2021 Parity Technologies (UK) Ltd.
//
// Permission is hereby granted, free of charge, to any
// person obtaining a copy of this software and associated
// documentation files (the "Software"), to deal in the
// Software without restriction, including without
// limitation the rights to use, copy, modify, merge,
// publish, distribute, sublicense, and/or sell copies of
// the Software, and to permit persons to whom the Software
// is furnished to do so, subject to the following
// conditions:
//
// The above copyright notice and this permission notice
// shall be included in all copies or substantial portions
// of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
// ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
// TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
// PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
// SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
// CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
// OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
// IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
// DEALINGS IN THE SOFTWARE.

//! Types to handle JSON-RPC request parameters according to the [spec](https://www.jsonrpc.org/specification#parameter_structures).
//! Some types come with a "*Ser" variant that implements [`serde::Serialize`]; these are used in
//! the client.

use std::{borrow::Cow, fmt};

use serde::{
    de::{self, Deserializer, Unexpected, Visitor},
    ser::Serializer,
    Deserialize, Serialize,
};
use serde_json::Value as JsonValue;

use crate::{error::ErrorCode, ErrorObject, ErrorObjectOwned};

/// JSON-RPC v2 marker type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TwoPointZero;

struct TwoPointZeroVisitor;

impl Visitor<'_> for TwoPointZeroVisitor {
    type Value = TwoPointZero;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str(r#"a string "2.0""#)
    }

    fn visit_str<E>(self, s: &str) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        match s {
            "2.0" => Ok(TwoPointZero),
            _ => Err(de::Error::invalid_value(Unexpected::Other("string"), &self)),
        }
    }
}

impl<'de> Deserialize<'de> for TwoPointZero {
    fn deserialize<D>(deserializer: D) -> Result<TwoPointZero, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_str(TwoPointZeroVisitor)
    }
}

impl Serialize for TwoPointZero {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str("2.0")
    }
}

/// Parameters sent with an incoming JSON-RPC request.
///
/// The data containing the params is a `Cow<&str>` and can either be a borrowed `&str` of JSON from
/// an incoming [`super::request::Request`] (which in turn borrows it from the input buffer that is
/// shared between requests); or, it can be an owned [`String`].
#[derive(Clone, Debug)]
pub struct Params<'a>(Option<Cow<'a, str>>);

impl<'a> Params<'a> {
    /// Create params
    pub fn new(raw: Option<&'a str>) -> Self {
        Self(raw.map(|r| r.trim().into()))
    }

    /// Obtain a sequence parser, [`ParamsSequence`].
    ///
    /// This allows sequential parsing of the incoming params, using an `Iterator`-style API and is
    /// useful when the RPC request has optional parameters at the tail that may or may not be
    /// present. An empty array, including one containing only JSON whitespace, has no parameters.
    pub fn sequence(&self) -> ParamsSequence<'_> {
        let json = self.as_str().unwrap_or_default();
        if let [b'[', inner @ .., b']'] = json.as_bytes() &&
            inner.iter().all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            return ParamsSequence("")
        }
        ParamsSequence(json)
    }

    /// Attempt to parse all parameters as an array or map into type `T`.
    pub fn parse<T>(&'a self) -> Result<T, ErrorObjectOwned>
    where
        T: Deserialize<'a>,
    {
        // NOTE(niklasad1): Option::None is serialized as `null` so we provide that here.
        let params = self.0.as_ref().map(AsRef::as_ref).unwrap_or("null");
        serde_json::from_str(params).map_err(invalid_params)
    }

    /// Attempt to parse parameters as an array of a single value of type `T`, and returns that
    /// value.
    pub fn one<T>(&'a self) -> Result<T, ErrorObjectOwned>
    where
        T: Deserialize<'a>,
    {
        self.parse::<[T; 1]>().map(|[res]| res)
    }

    /// Convert `Params<'a>` to `Params<'static>` so that it can be moved across threads.
    ///
    /// This will cause an allocation if the params internally are using a borrowed JSON slice.
    pub fn into_owned(self) -> Params<'static> {
        Params(self.0.map(|s| Cow::Owned(s.into_owned())))
    }

    /// Return the length of underlying JSON string in number of bytes.
    pub fn len_bytes(&self) -> usize {
        match self.0 {
            Some(ref cow) => cow.len(),
            None => 0,
        }
    }

    /// Return the underlying JSON string as a `&str`.
    pub fn as_str(&self) -> Option<&str> {
        match self.0 {
            Some(ref cow) => Some(cow.as_ref()),
            None => None,
        }
    }
}

/// An `Iterator`-like parser for a sequence of [`Params`].
///
/// This will parse the params one at a time, and allows for graceful handling of optional
/// parameters at the tail; other use cases are likely better served by [`Params::parse`]. The
/// reason this is not an actual [`Iterator`] is that params parsing (often) yields values of
/// different types.
///
/// Regards empty array `[]` as no parameters provided.
#[derive(Debug, Copy, Clone)]
pub struct ParamsSequence<'a>(&'a str);

impl<'a> ParamsSequence<'a> {
    fn next_inner<T>(&mut self) -> Option<Result<T, ErrorObjectOwned>>
    where
        T: Deserialize<'a>,
    {
        let mut json = self.0;
        match json.chars().next()? {
            ']' => {
                self.0 = "";
                return None;
            }
            '[' | ',' => json = &json[1..],
            found => {
                let errmsg =
                    format!("Invalid params. Expected one of '[', ']' or ',' but found {found:?}");
                return Some(Err(invalid_params(errmsg)));
            }
        }

        let mut iter = serde_json::Deserializer::from_str(json).into_iter::<T>();

        match iter.next()? {
            Ok(value) => {
                self.0 = json[iter.byte_offset()..].trim_start();

                Some(Ok(value))
            }
            Err(e) => {
                self.0 = "";
                Some(Err(invalid_params(e)))
            }
        }
    }

    /// Parse the next parameter to type `T`
    ///
    /// ```
    /// # use jsonrpsee_types::params::Params;
    /// let params = Params::new(Some(r#"[true, 10, "foo"]"#));
    /// let mut seq = params.sequence();
    ///
    /// let a: bool = seq.next().unwrap();
    /// let b: i32 = seq.next().unwrap();
    /// let c: &str = seq.next().unwrap();
    ///
    /// assert_eq!(a, true);
    /// assert_eq!(b, 10);
    /// assert_eq!(c, "foo");
    /// ```
    #[allow(clippy::should_implement_trait)]
    pub fn next<T>(&mut self) -> Result<T, ErrorObjectOwned>
    where
        T: Deserialize<'a>,
    {
        match self.next_inner() {
            Some(result) => result,
            None => Err(invalid_params("No more params")),
        }
    }

    /// Parse the next optional parameter to type `Option<T>`.
    ///
    /// The result will be `None` for `null`, and for missing values in the supplied JSON array.
    ///
    /// ```
    /// # use jsonrpsee_types::params::Params;
    /// let params = Params::new(Some(r#"[1, 2, null]"#));
    /// let mut seq = params.sequence();
    ///
    /// let params: [Option<u32>; 4] = [
    ///     seq.optional_next().unwrap(),
    ///     seq.optional_next().unwrap(),
    ///     seq.optional_next().unwrap(),
    ///     seq.optional_next().unwrap(),
    /// ];
    ///
    /// assert_eq!(params, [Some(1), Some(2), None, None]);
    /// ```
    pub fn optional_next<T>(&mut self) -> Result<Option<T>, ErrorObjectOwned>
    where
        T: Deserialize<'a>,
    {
        match self.next_inner::<Option<T>>() {
            Some(result) => result,
            None => Ok(None),
        }
    }
}

/// Id of a subscription, communicated by the server.
#[derive(Debug, PartialEq, Clone, Hash, Eq, Serialize)]
#[serde(untagged)]
pub enum SubscriptionId<'a> {
    /// Numeric id
    Num(u64),
    /// String id
    Str(Cow<'a, str>),
}

impl From<SubscriptionId<'_>> for JsonValue {
    fn from(sub_id: SubscriptionId) -> Self {
        match sub_id {
            SubscriptionId::Num(n) => n.into(),
            SubscriptionId::Str(s) => s.into_owned().into(),
        }
    }
}

impl From<u64> for SubscriptionId<'_> {
    fn from(sub_id: u64) -> Self {
        Self::Num(sub_id)
    }
}

impl From<String> for SubscriptionId<'_> {
    fn from(sub_id: String) -> Self {
        Self::Str(sub_id.into())
    }
}

impl<'a> TryFrom<JsonValue> for SubscriptionId<'a> {
    type Error = ();

    fn try_from(json: JsonValue) -> Result<SubscriptionId<'a>, ()> {
        match json {
            JsonValue::String(s) => Ok(SubscriptionId::Str(s.into())),
            JsonValue::Number(n) => {
                if let Some(n) = n.as_u64() {
                    Ok(SubscriptionId::Num(n))
                } else {
                    Err(())
                }
            }
            _ => Err(()),
        }
    }
}

impl SubscriptionId<'_> {
    /// Convert `SubscriptionId<'a>` to `SubscriptionId<'static>` so that it can be moved across
    /// threads.
    ///
    /// This can cause an allocation if the id is a string.
    pub fn into_owned(self) -> SubscriptionId<'static> {
        match self {
            SubscriptionId::Num(num) => SubscriptionId::Num(num),
            SubscriptionId::Str(s) => SubscriptionId::Str(Cow::Owned(s.into_owned())),
        }
    }
}

struct SubscriptionIdVisitor;

impl<'de> Visitor<'de> for SubscriptionIdVisitor {
    type Value = SubscriptionId<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("an unsigned integer or a string")
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(SubscriptionId::Num(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        u64::try_from(v)
            .map(SubscriptionId::Num)
            .map_err(|_| de::Error::invalid_value(Unexpected::Signed(v), &self))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(SubscriptionId::Str(Cow::Owned(v.to_owned())))
    }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
        Ok(SubscriptionId::Str(Cow::Borrowed(v)))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(SubscriptionId::Str(Cow::Owned(v)))
    }
}

/// Parses the id without buffering it: the untagged derive would first copy a peer-supplied array
/// or object into an intermediate tree before rejecting it.
impl<'de: 'a, 'a> Deserialize<'de> for SubscriptionId<'a> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(SubscriptionIdVisitor)
    }
}

/// Request Id
#[derive(Debug, PartialEq, Clone, Hash, Eq, Serialize, PartialOrd, Ord)]
#[serde(untagged)]
pub enum Id<'a> {
    /// Null
    Null,
    /// Numeric id
    Number(u64),
    /// String id
    Str(Cow<'a, str>),
}

impl Id<'_> {
    /// If the Id is a number, returns the associated number. Returns None otherwise.
    pub fn as_number(&self) -> Option<&u64> {
        match self {
            Self::Number(n) => Some(n),
            _ => None,
        }
    }

    /// If the Id is a String, returns the associated str. Returns None otherwise.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_ref()),
            _ => None,
        }
    }

    /// Convert `Id<'a>` to `Id<'static>` so that it can be moved across threads.
    ///
    /// This can cause an allocation if the id is a string.
    pub fn into_owned(self) -> Id<'static> {
        match self {
            Id::Null => Id::Null,
            Id::Number(num) => Id::Number(num),
            Id::Str(s) => Id::Str(Cow::Owned(s.into_owned())),
        }
    }
}

impl std::fmt::Display for Id<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Id::Null => f.write_str("null"),
            Id::Number(n) => f.write_str(&n.to_string()),
            Id::Str(s) => f.write_str(s),
        }
    }
}

struct IdVisitor;

impl<'de> Visitor<'de> for IdVisitor {
    type Value = Id<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("null, an unsigned integer or a string")
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Id::Null)
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Id::Number(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
    where
        E: de::Error,
    {
        u64::try_from(v)
            .map(Id::Number)
            .map_err(|_| de::Error::invalid_value(Unexpected::Signed(v), &self))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Id::Str(Cow::Owned(v.to_owned())))
    }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E> {
        Ok(Id::Str(Cow::Borrowed(v)))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(Id::Str(Cow::Owned(v)))
    }
}

/// Parses the id without buffering it: the untagged derive would first copy a peer-supplied array
/// or object into an intermediate tree before rejecting it.
impl<'de: 'a, 'a> Deserialize<'de> for Id<'a> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(IdVisitor)
    }
}

/// Maximum message length of an invalid-params error, which can quote request input.
const MAX_INVALID_PARAMS_MESSAGE: usize = 1024;

fn invalid_params(e: impl fmt::Display) -> ErrorObjectOwned {
    let mut message = BoundedMessage(String::new());
    // A full message makes the writer fail, which stops formatting the rest of the error.
    let _ = fmt::Write::write_fmt(&mut message, format_args!("{e}"));
    ErrorObject::owned(ErrorCode::InvalidParams.code(), message.0, None::<()>)
}

// Keeps the first `MAX_INVALID_PARAMS_MESSAGE` bytes written to it, cut at a char boundary.
struct BoundedMessage(String);

impl fmt::Write for BoundedMessage {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let room = MAX_INVALID_PARAMS_MESSAGE - self.0.len();
        self.0.push_str(&s[..s.floor_char_boundary(room)]);
        if s.len() > room {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

#[cfg(all(test, not(all(feature = "fuzz", dst))))]
mod test {
    use super::*;
    use crate::response::SubscriptionPayload;

    #[test]
    fn id_deserialization() {
        let s = r#""2""#;
        let deserialized: Id = serde_json::from_str(s).unwrap();
        match deserialized {
            Id::Str(ref cow) => {
                assert!(matches!(cow, Cow::Borrowed(_)));
                assert_eq!(cow, "2");
            }
            _ => panic!("Expected Id::Str"),
        }

        let s = r#"2"#;
        let deserialized: Id = serde_json::from_str(s).unwrap();
        assert_eq!(deserialized, Id::Number(2));

        let s = r#""2x""#;
        let deserialized: Id = serde_json::from_str(s).unwrap();
        assert_eq!(deserialized, Id::Str(Cow::Borrowed("2x")));

        let s = r#"[1337]"#;
        assert!(serde_json::from_str::<Id>(s).is_err());

        let s = r#"[null, 0, 2, "\"3"]"#;
        let deserialized: Vec<Id> = serde_json::from_str(s).unwrap();
        assert_eq!(
            deserialized,
            vec![Id::Null, Id::Number(0), Id::Number(2), Id::Str("\"3".into())]
        );
    }

    #[test]
    fn id_deserialization_accepts_scalars() {
        let test_vector = [
            ("null", Id::Null),
            ("0", Id::Number(0)),
            ("18446744073709551615", Id::Number(u64::MAX)),
            (r#""""#, Id::Str("".into())),
            (r#""abc""#, Id::Str("abc".into())),
        ];

        for (ser, expected) in test_vector {
            let id: Id = serde_json::from_str(ser).unwrap();
            assert_eq!(id, expected);
            assert_eq!(serde_json::to_string(&id).unwrap(), ser);
        }
    }

    #[test]
    fn id_deserialization_borrows_only_when_possible() {
        let id: Id = serde_json::from_str(r#""abc""#).unwrap();
        assert!(matches!(id, Id::Str(Cow::Borrowed("abc"))));

        // Escapes can't be borrowed from the input.
        let id: Id = serde_json::from_str(r#""a\nc""#).unwrap();
        assert!(matches!(id, Id::Str(Cow::Owned(_))));
        assert_eq!(id, Id::Str("a\nc".into()));

        let id = Id::deserialize(JsonValue::from("abc")).unwrap();
        assert!(matches!(id, Id::Str(Cow::Owned(_))));
    }

    #[test]
    fn id_deserialization_rejects_non_scalars() {
        let test_vector = [
            ("-1", "invalid value: integer `-1`, expected null, an unsigned integer or a string at line 1 column 2"),
            ("1.5", "invalid type: floating point `1.5`, expected null, an unsigned integer or a string at line 1 column 3"),
            ("true", "invalid type: boolean `true`, expected null, an unsigned integer or a string at line 1 column 4"),
            ("[1]", "invalid type: sequence, expected null, an unsigned integer or a string at line 1 column 1"),
            (r#"{"a":1}"#, "invalid type: map, expected null, an unsigned integer or a string at line 1 column 1"),
        ];

        for (ser, expected) in test_vector {
            let err = serde_json::from_str::<Id>(ser).unwrap_err();
            assert_eq!(err.to_string(), expected);
        }
    }

    #[test]
    fn id_serialization() {
        let d = vec![
            Id::Null,
            Id::Number(0),
            Id::Number(2),
            Id::Number(3),
            Id::Str("\"3".into()),
            Id::Str("test".into()),
        ];
        let serialized = serde_json::to_string(&d).unwrap();
        assert_eq!(serialized, r#"[null,0,2,3,"\"3","test"]"#);
    }

    #[test]
    fn params_parse() {
        let none = Params::new(None);
        assert!(none.sequence().next::<u64>().is_err());
        assert!(none.parse::<Option<u64>>().is_ok());
        assert_eq!(none.len_bytes(), 0);

        let array_params = Params::new(Some("[1, 2, 3]"));
        assert_eq!(array_params.len_bytes(), 9);
        let arr: Result<[u64; 3], _> = array_params.parse();
        assert!(arr.is_ok());

        let mut seq = array_params.sequence();

        assert_eq!(seq.next::<u64>().unwrap(), 1);
        assert_eq!(seq.next::<u64>().unwrap(), 2);
        assert_eq!(seq.next::<u64>().unwrap(), 3);
        assert!(seq.next::<u64>().is_err());

        let array_one = Params::new(Some("[1]"));
        assert_eq!(array_one.len_bytes(), 3);
        let one: Result<u64, _> = array_one.one();
        assert!(one.is_ok());

        let object_params = Params::new(Some(r#"{"beef":99,"dinner":0}"#));
        assert_eq!(object_params.len_bytes(), 22);
        let obj: Result<JsonValue, _> = object_params.parse();
        assert!(obj.is_ok());
    }

    #[test]
    fn params_parse_empty_json() {
        let array_params = Params::new(Some("[]"));
        let arr: Result<Vec<u64>, _> = array_params.parse();
        assert!(arr.is_ok());

        let obj_params = Params::new(Some("{}"));
        let obj: Result<JsonValue, _> = obj_params.parse();
        assert!(obj.is_ok());
    }

    #[test]
    fn params_sequence_borrows() {
        let params = Params::new(Some(r#"["foo", "bar"]"#));
        let mut seq = params.sequence();

        assert_eq!(seq.next::<&str>().unwrap(), "foo");
        assert_eq!(seq.next::<&str>().unwrap(), "bar");
        assert!(seq.next::<&str>().is_err());

        // It's ok to parse the params again.
        let params: (&str, &str) = params.parse().unwrap();
        assert_eq!(params, ("foo", "bar"));
    }

    #[test]
    fn two_point_zero_serde_works() {
        let initial_ser = r#""2.0""#;
        // The fact that it was deserialized is enough.
        let two_point_zero: TwoPointZero = serde_json::from_str(initial_ser).unwrap();
        let serialized = serde_json::to_string(&two_point_zero).unwrap();
        assert_eq!(serialized, initial_ser);
    }

    #[test]
    fn subscription_id_serde_works() {
        let test_vector =
            &[("42", SubscriptionId::Num(42)), (r#""one""#, SubscriptionId::Str("one".into()))];

        for (initial_ser, expected) in test_vector {
            let id: SubscriptionId = serde_json::from_str(initial_ser).unwrap();
            assert_eq!(&id, expected);
            let serialized = serde_json::to_string(&id).unwrap();
            assert_eq!(&serialized, initial_ser);
        }
    }

    #[test]
    fn subscription_id_deserialization_borrows_only_when_possible() {
        let id: SubscriptionId = serde_json::from_str(r#""abc""#).unwrap();
        assert!(matches!(id, SubscriptionId::Str(Cow::Borrowed("abc"))));

        // Escapes can't be borrowed from the input.
        let id: SubscriptionId = serde_json::from_str(r#""a\nc""#).unwrap();
        assert!(matches!(id, SubscriptionId::Str(Cow::Owned(_))));
        assert_eq!(id, SubscriptionId::Str("a\nc".into()));

        let id = SubscriptionId::deserialize(JsonValue::from("abc")).unwrap();
        assert!(matches!(id, SubscriptionId::Str(Cow::Owned(_))));

        let id: SubscriptionId = serde_json::from_str("18446744073709551615").unwrap();
        assert_eq!(id, SubscriptionId::Num(u64::MAX));
    }

    #[test]
    fn subscription_id_deserialization_rejects_non_scalars() {
        let test_vector = [
            ("null", "invalid type: null, expected an unsigned integer or a string at line 1 column 4"),
            ("-1", "invalid value: integer `-1`, expected an unsigned integer or a string at line 1 column 2"),
            ("1.5", "invalid type: floating point `1.5`, expected an unsigned integer or a string at line 1 column 3"),
            ("true", "invalid type: boolean `true`, expected an unsigned integer or a string at line 1 column 4"),
            ("[1]", "invalid type: sequence, expected an unsigned integer or a string at line 1 column 1"),
            (r#"{"a":1}"#, "invalid type: map, expected an unsigned integer or a string at line 1 column 1"),
        ];

        for (ser, expected) in test_vector {
            let err = serde_json::from_str::<SubscriptionId>(ser).unwrap_err();
            assert_eq!(err.to_string(), expected);
        }

        // The unsubscribe path parses the id out of the params.
        let params = Params::new(Some("[[0,0,0]]"));
        assert!(params.one::<SubscriptionId>().is_err());
    }

    #[test]
    fn subscription_params_serialize_work() {
        let ser = serde_json::to_string(&SubscriptionPayload {
            subscription: SubscriptionId::Num(12),
            result: "goal",
        })
        .unwrap();
        let exp = r#"{"subscription":12,"result":"goal"}"#;
        assert_eq!(ser, exp);
    }

    #[test]
    fn subscription_params_deserialize_work() {
        let ser = r#"{"subscription":"9","result":"offside"}"#;
        assert!(
            serde_json::from_str::<SubscriptionPayload<()>>(ser).is_err(),
            "invalid type should not be deserializable"
        );
        let dsr: SubscriptionPayload<JsonValue> = serde_json::from_str(ser).unwrap();
        assert_eq!(dsr.subscription, SubscriptionId::Str("9".into()));
        assert_eq!(dsr.result, serde_json::json!("offside"));
    }

    #[test]
    fn params_sequence_optional_ignore_empty() {
        let params = Params::new(Some(r#"["foo", "bar"]"#));
        let mut seq = params.sequence();

        assert_eq!(seq.optional_next::<&str>().unwrap(), Some("foo"));
        assert_eq!(seq.optional_next::<&str>().unwrap(), Some("bar"));

        let params = Params::new(Some(r#"[]"#));
        let mut seq = params.sequence();
        assert!(seq.optional_next::<&str>().unwrap().is_none());

        let params = Params::new(Some(r#"   []		"#));
        let mut seq = params.sequence();
        assert!(seq.optional_next::<&str>().unwrap().is_none());

        let params = Params::new(Some(r#"{}"#));
        let mut seq = params.sequence();
        assert!(seq.optional_next::<&str>().is_err(), "JSON object not supported by RpcSequence");

        let params = Params::new(Some(r#"[12, "[]", [], {}]"#));
        let mut seq = params.sequence();
        assert_eq!(seq.optional_next::<u64>().unwrap(), Some(12));
        assert_eq!(seq.optional_next::<&str>().unwrap(), Some("[]"));
        assert_eq!(seq.optional_next::<Vec<u8>>().unwrap(), Some(vec![]));
        assert_eq!(seq.optional_next::<serde_json::Value>().unwrap(), Some(serde_json::json!({})));
    }

    #[test]
    fn params_sequence_optional_nesting_works() {
        let nested = Params::new(Some(r#"[1, [2], [3, 4], [[5], [6,7], []], {"named":7}]"#));
        let mut seq = nested.sequence();
        assert_eq!(seq.optional_next::<i8>().unwrap(), Some(1));
        assert_eq!(seq.optional_next::<[i8; 1]>().unwrap(), Some([2]));
        assert_eq!(seq.optional_next::<Vec<u16>>().unwrap(), Some(vec![3, 4]));
        assert_eq!(
            seq.optional_next::<Vec<Vec<u32>>>().unwrap(),
            Some(vec![vec![5], vec![6, 7], vec![]])
        );
        assert_eq!(
            seq.optional_next::<serde_json::Value>().unwrap(),
            Some(serde_json::json!({"named":7}))
        );
    }

    #[test]
    fn invalid_params_message_is_truncated_at_a_char_boundary() {
        // serde quotes the whole mismatched string in its error.
        let params = format!(r#"["{}"]"#, "🦀".repeat(MAX_INVALID_PARAMS_MESSAGE));
        let err = Params::new(Some(&params)).sequence().next::<u64>().unwrap_err();
        assert!(err.data().is_none());
        assert_eq!(err.message(), format!("invalid type: string \"{}", "🦀".repeat(250)));
    }

    // A full message stops formatting, so a long error is never built whole.
    #[test]
    fn invalid_params_stops_formatting_a_full_message() {
        struct Chunks(std::cell::Cell<usize>);
        impl fmt::Display for Chunks {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                (0..2 * MAX_INVALID_PARAMS_MESSAGE).try_for_each(|_| {
                    self.0.set(self.0.get() + 1);
                    f.write_str("a")
                })
            }
        }

        let chunks = Chunks(Default::default());
        assert_eq!(invalid_params(&chunks).message().len(), MAX_INVALID_PARAMS_MESSAGE);
        assert_eq!(chunks.0.get(), MAX_INVALID_PARAMS_MESSAGE + 1);
    }

    #[ephyra::test]
    fn positional_params_ignore_json_whitespace(values: Vec<Option<String>>, layout: u8) {
        let whitespace = ["", " ", "\t", "\r", "\n", " \r\n\t"];
        let pad = whitespace[usize::from(layout) % whitespace.len()];
        let items: Vec<_> =
            values.iter().map(|value| serde_json::to_string(value).unwrap()).collect();
        let raw = format!("[{pad}{}{pad}]", items.join(&format!("{pad},{pad}")));
        let params = Params::new(Some(&raw));
        let mut seq = params.sequence();

        for expected in params.parse::<Vec<Option<String>>>().unwrap() {
            assert_eq!(seq.next::<Option<String>>().unwrap(), expected);
        }
        assert_eq!(seq.next::<String>(), Err(invalid_params("No more params")));
        assert_eq!(seq.optional_next::<String>().unwrap(), None);
    }

    #[test]
    fn empty_params_only_allow_json_whitespace() {
        let params = Params::new(Some("[\u{000c}]"));
        assert_eq!(
            params.sequence().optional_next::<String>(),
            Err(invalid_params("expected value at line 1 column 1"))
        );
    }
}
