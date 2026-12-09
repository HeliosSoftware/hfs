//! A serializer that writes the entries of a value into a map that is already
//! being serialized.
//!
//! The `FhirSerde` derive uses it for `#[fhir_serde(flatten)]` fields, such as
//! the choice element of a resource: the field's own entries become entries of
//! the enclosing object.

use serde::ser::{self, Impossible, Serialize, SerializeMap, SerializeStruct, Serializer};

/// Serializes a value's entries into the map `M`, which the caller began and
/// will end.
///
/// A map, a struct and a newtype variant are written as entries. `None` and
/// the unit value write nothing, and `Some` and a newtype struct are looked
/// through. Any other value is refused with an error: it has no entries to
/// flatten.
pub struct FlatMapSerializer<'a, M: 'a>(pub &'a mut M);

fn not_flattenable<E: ser::Error>(what: &str) -> E {
    E::custom(format_args!(
        "can only flatten structs and maps (got {what})"
    ))
}

macro_rules! refuse {
    ($($method:ident($ty:ty) => $what:literal,)*) => {
        $(
            fn $method(self, _: $ty) -> Result<Self::Ok, Self::Error> {
                Err(not_flattenable($what))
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
        serialize_u8(u8) => "an integer",
        serialize_u16(u16) => "an integer",
        serialize_u32(u32) => "an integer",
        serialize_u64(u64) => "an integer",
        serialize_f32(f32) => "a float",
        serialize_f64(f64) => "a float",
        serialize_char(char) => "a char",
        serialize_str(&str) => "a string",
        serialize_bytes(&[u8]) => "a byte array",
    }

    fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }

    fn serialize_some<T>(self, value: &T) -> Result<Self::Ok, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<Self::Ok, Self::Error> {
        Ok(())
    }

    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        self.0.serialize_entry(variant, &())
    }

    fn serialize_newtype_struct<T>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error>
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
    ) -> Result<Self::Ok, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.0.serialize_entry(variant, value)
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Err(not_flattenable("a sequence"))
    }

    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Err(not_flattenable("a tuple"))
    }

    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Err(not_flattenable("a tuple struct"))
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Err(not_flattenable("a tuple variant"))
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(FlatMapEntries(self.0))
    }

    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        Ok(FlatMapEntries(self.0))
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Err(not_flattenable("a struct variant"))
    }
}

/// The entries of a flattened map or struct, forwarded to the enclosing map.
/// Ending it leaves the enclosing map open.
pub struct FlatMapEntries<'a, M: 'a>(&'a mut M);

impl<M> SerializeMap for FlatMapEntries<'_, M>
where
    M: SerializeMap,
{
    type Ok = ();
    type Error = M::Error;

    fn serialize_key<T>(&mut self, key: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.0.serialize_key(key)
    }

    fn serialize_value<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.0.serialize_value(value)
    }

    fn serialize_entry<K, V>(&mut self, key: &K, value: &V) -> Result<(), Self::Error>
    where
        K: ?Sized + Serialize,
        V: ?Sized + Serialize,
    {
        self.0.serialize_entry(key, value)
    }

    fn end(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

impl<M> SerializeStruct for FlatMapEntries<'_, M>
where
    M: SerializeMap,
{
    type Ok = ();
    type Error = M::Error;

    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        self.0.serialize_entry(key, value)
    }

    fn end(self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::BTreeMap;

    /// An object with one entry before and one after the flattened value.
    struct Outer<T>(T);

    impl<T: Serialize> Serialize for Outer<T> {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut state = serializer.serialize_map(None)?;
            state.serialize_entry("before", &1)?;
            self.0.serialize(FlatMapSerializer(&mut state))?;
            state.serialize_entry("after", &2)?;
            state.end()
        }
    }

    #[derive(serde::Serialize)]
    struct Inner {
        a: &'static str,
        b: Option<u8>,
    }

    #[derive(serde::Serialize)]
    enum Choice {
        #[serde(rename = "valueString")]
        String(&'static str),
        #[serde(rename = "valueAbsent")]
        Absent,
    }

    #[derive(serde::Serialize)]
    struct Wrapper(Inner);

    fn flattened<T: Serialize>(value: T) -> serde_json::Value {
        serde_json::to_value(Outer(value)).expect("serializes")
    }

    #[test]
    fn a_struct_and_a_map_become_entries_of_the_enclosing_object() {
        assert_eq!(
            flattened(Inner { a: "x", b: None }),
            json!({"before": 1, "a": "x", "b": null, "after": 2})
        );
        assert_eq!(
            flattened(BTreeMap::from([("k1", 10), ("k2", 20)])),
            json!({"before": 1, "k1": 10, "k2": 20, "after": 2})
        );
    }

    #[test]
    fn a_newtype_variant_becomes_one_entry_named_after_the_variant() {
        assert_eq!(
            flattened(Choice::String("s")),
            json!({"before": 1, "valueString": "s", "after": 2})
        );
        assert_eq!(
            flattened(Choice::Absent),
            json!({"before": 1, "valueAbsent": null, "after": 2})
        );
    }

    #[test]
    fn an_option_and_a_newtype_struct_are_looked_through() {
        assert_eq!(
            flattened(Some(Choice::String("s"))),
            json!({"before": 1, "valueString": "s", "after": 2})
        );
        assert_eq!(flattened(None::<Choice>), json!({"before": 1, "after": 2}));
        assert_eq!(flattened(()), json!({"before": 1, "after": 2}));
        assert_eq!(
            flattened(Wrapper(Inner { a: "x", b: Some(3) })),
            json!({"before": 1, "a": "x", "b": 3, "after": 2})
        );
    }

    #[test]
    fn a_value_without_entries_is_refused() {
        for error in [
            serde_json::to_value(Outer(7)).unwrap_err(),
            serde_json::to_value(Outer("text")).unwrap_err(),
            serde_json::to_value(Outer(vec![1, 2])).unwrap_err(),
            serde_json::to_value(Outer((1, 2))).unwrap_err(),
        ] {
            assert!(
                error
                    .to_string()
                    .contains("can only flatten structs and maps"),
                "{error}"
            );
        }
    }
}
