//! Serializing a value into the map of its parent (`#[fhir_serde(flatten)]`).
//!
//! The `FhirSerde` derive writes a flattened field with [`FlatMapSerializer`].
//! It used serde's own serializer of that name, which lives in serde's private
//! module; serde renames that module from one release to the next (since
//! 1.0.225 its name carries the version), so generated code that names it
//! holds the whole workspace to one serde release. This one is ours.

use serde::ser::{self, Impossible, Serialize, SerializeMap, SerializeStruct, Serializer};

/// A [`Serializer`] that writes the entries of the value it is given into an
/// open map `M`, instead of starting a value of its own.
///
/// It accepts what a flattened FHIR field serializes as:
///
/// - a map or a struct, whose entries or fields become entries of `M`;
/// - `None`, `()` and a unit struct, which add nothing;
/// - `Some(value)` and a newtype struct, which are flattened as their content;
/// - a newtype variant, which becomes the entry `variant: value`, and a unit
///   variant, which becomes the entry `variant: null`.
///
/// That is what serde's own serializer does with them. A scalar, a sequence
/// and a tuple have no entries to add and are an error, as in serde. A tuple
/// variant and a struct variant are an error too; serde buffers and flattens
/// those, and nothing here needs it.
pub struct FlatMapSerializer<'a, M: 'a>(pub &'a mut M);

impl<M> FlatMapSerializer<'_, M>
where
    M: SerializeMap,
{
    fn unsupported(what: &str) -> M::Error {
        ser::Error::custom(format_args!(
            "can only flatten structs and maps (got {what})"
        ))
    }
}

macro_rules! refuse {
    ($($method:ident($ty:ty) => $what:literal,)*) => {
        $(
            fn $method(self, _: $ty) -> Result<Self::Ok, Self::Error> {
                Err(Self::unsupported($what))
            }
        )*
    };
}

impl<'a, M> Serializer for FlatMapSerializer<'a, M>
where
    M: SerializeMap + 'a,
{
    type Ok = ();
    type Error = M::Error;

    type SerializeSeq = Impossible<(), M::Error>;
    type SerializeTuple = Impossible<(), M::Error>;
    type SerializeTupleStruct = Impossible<(), M::Error>;
    type SerializeTupleVariant = Impossible<(), M::Error>;
    type SerializeMap = FlatMapEntries<'a, M>;
    type SerializeStruct = FlatMapEntries<'a, M>;
    type SerializeStructVariant = Impossible<(), M::Error>;

    refuse! {
        serialize_bool(bool) => "a boolean",
        serialize_i8(i8) => "an integer",
        serialize_i16(i16) => "an integer",
        serialize_i32(i32) => "an integer",
        serialize_i64(i64) => "an integer",
        serialize_i128(i128) => "an integer",
        serialize_u8(u8) => "an integer",
        serialize_u16(u16) => "an integer",
        serialize_u32(u32) => "an integer",
        serialize_u64(u64) => "an integer",
        serialize_u128(u128) => "an integer",
        serialize_f32(f32) => "a float",
        serialize_f64(f64) => "a float",
        serialize_char(char) => "a char",
        serialize_str(&str) => "a string",
        serialize_bytes(&[u8]) => "a byte array",
    }

    fn serialize_none(self) -> Result<(), M::Error> {
        Ok(())
    }

    fn serialize_some<T>(self, value: &T) -> Result<(), M::Error>
    where
        T: ?Sized + Serialize,
    {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<(), M::Error> {
        Ok(())
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<(), M::Error> {
        Ok(())
    }

    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<(), M::Error> {
        self.0.serialize_entry(variant, &())
    }

    fn serialize_newtype_struct<T>(self, _: &'static str, value: &T) -> Result<(), M::Error>
    where
        T: ?Sized + Serialize,
    {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), M::Error>
    where
        T: ?Sized + Serialize,
    {
        self.0.serialize_entry(variant, value)
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, M::Error> {
        Err(Self::unsupported("a sequence"))
    }

    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, M::Error> {
        Err(Self::unsupported("a tuple"))
    }

    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, M::Error> {
        Err(Self::unsupported("a tuple struct"))
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, M::Error> {
        Err(Self::unsupported("a tuple variant"))
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, M::Error> {
        Ok(FlatMapEntries(self.0))
    }

    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, M::Error> {
        Ok(FlatMapEntries(self.0))
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, M::Error> {
        Err(Self::unsupported("a struct variant"))
    }
}

/// The map or struct being flattened: each entry goes to the parent's map,
/// which stays open when this one ends.
pub struct FlatMapEntries<'a, M: 'a>(&'a mut M);

impl<'a, M> SerializeMap for FlatMapEntries<'a, M>
where
    M: SerializeMap + 'a,
{
    type Ok = ();
    type Error = M::Error;

    fn serialize_key<T>(&mut self, key: &T) -> Result<(), M::Error>
    where
        T: ?Sized + Serialize,
    {
        self.0.serialize_key(key)
    }

    fn serialize_value<T>(&mut self, value: &T) -> Result<(), M::Error>
    where
        T: ?Sized + Serialize,
    {
        self.0.serialize_value(value)
    }

    fn serialize_entry<K, V>(&mut self, key: &K, value: &V) -> Result<(), M::Error>
    where
        K: ?Sized + Serialize,
        V: ?Sized + Serialize,
    {
        self.0.serialize_entry(key, value)
    }

    fn end(self) -> Result<(), M::Error> {
        Ok(())
    }
}

impl<'a, M> SerializeStruct for FlatMapEntries<'a, M>
where
    M: SerializeMap + 'a,
{
    type Ok = ();
    type Error = M::Error;

    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), M::Error>
    where
        T: ?Sized + Serialize,
    {
        self.0.serialize_entry(key, value)
    }

    fn end(self) -> Result<(), M::Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::FlatMapSerializer;
    use serde::ser::{Serialize, SerializeMap, Serializer};
    use serde_json::json;
    use std::collections::BTreeMap;

    /// A parent that writes `before`, the flattened `inner`, then `after`.
    struct Parent<T>(T);

    impl<T: Serialize> Serialize for Parent<T> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut state = serializer.serialize_map(None)?;
            state.serialize_entry("before", &1)?;
            self.0.serialize(FlatMapSerializer(&mut state))?;
            state.serialize_entry("after", &2)?;
            state.end()
        }
    }

    #[derive(serde::Serialize)]
    struct Fields {
        a: &'static str,
        b: Option<u8>,
    }

    #[derive(serde::Serialize)]
    struct Wrapper(Fields);

    #[derive(serde::Serialize)]
    struct Nothing;

    #[derive(serde::Serialize)]
    enum Choice {
        #[serde(rename = "valueString")]
        String(&'static str),
        Unit,
        Tuple(u8, u8),
        Struct {
            x: u8,
        },
    }

    fn flat<T: Serialize>(inner: T) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::to_value(Parent(inner))
    }

    #[test]
    fn a_struct_and_a_map_become_entries_of_the_parent_in_order() {
        let fields = || Fields { a: "x", b: None };
        let expected = json!({"before": 1, "a": "x", "b": null, "after": 2});
        assert_eq!(flat(fields()).unwrap(), expected);
        assert_eq!(flat(Wrapper(fields())).unwrap(), expected);
        assert_eq!(flat(Some(fields())).unwrap(), expected);
        assert_eq!(
            serde_json::to_string(&Parent(fields())).unwrap(),
            r#"{"before":1,"a":"x","b":null,"after":2}"#
        );

        let map: BTreeMap<&str, u8> = [("k", 7), ("l", 8)].into();
        assert_eq!(
            flat(map).unwrap(),
            json!({"before": 1, "k": 7, "l": 8, "after": 2})
        );
    }

    #[test]
    fn nothing_adds_nothing() {
        let expected = json!({"before": 1, "after": 2});
        assert_eq!(flat(None::<Fields>).unwrap(), expected);
        assert_eq!(flat(()).unwrap(), expected);
        assert_eq!(flat(Nothing).unwrap(), expected);
    }

    #[test]
    fn a_unit_variant_is_one_null_entry() {
        assert_eq!(
            flat(Choice::Unit).unwrap(),
            json!({"before": 1, "Unit": null, "after": 2})
        );
    }

    #[test]
    fn a_newtype_variant_is_one_entry() {
        assert_eq!(
            flat(Choice::String("s")).unwrap(),
            json!({"before": 1, "valueString": "s", "after": 2})
        );
    }

    #[test]
    fn a_value_without_entries_is_refused() {
        for (result, what) in [
            (flat(true), "a boolean"),
            (flat(3_u8), "an integer"),
            (flat(1.5_f64), "a float"),
            (flat("text"), "a string"),
            (flat(vec![1, 2]), "a sequence"),
            (flat((1, 2)), "a tuple"),
            (flat(Choice::Tuple(1, 2)), "a tuple variant"),
            (flat(Choice::Struct { x: 1 }), "a struct variant"),
        ] {
            let message = result.expect_err(what).to_string();
            assert_eq!(
                message,
                format!("can only flatten structs and maps (got {what})")
            );
        }
    }
}
