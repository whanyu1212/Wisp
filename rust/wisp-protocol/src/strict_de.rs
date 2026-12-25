//! Streaming duplicate-key rejection and O(1) discriminator dispatch without a DOM round-trip.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

use serde::de::value::{BorrowedStrDeserializer, MapAccessDeserializer, StringDeserializer};
use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, EnumAccess, Error, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};
use serde_json::Value;

pub(crate) trait TaggedDeserializer<'de> {
    type Output;

    fn deserialize_with_tag<D>(self, tag: &str, deserializer: D) -> Result<Self::Output, D::Error>
    where
        D: Deserializer<'de>;
}

pub(crate) struct StrictJsonValue(pub(crate) Value);

impl<'de> Deserialize<'de> for StrictJsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StrictValueVisitor;

        impl<'de> Visitor<'de> for StrictValueVisitor {
            type Value = StrictJsonValue;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON value without duplicate object fields")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Bool(value)))
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Number(value.into())))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Number(value.into())))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: Error,
            {
                serde_json::Number::from_f64(value)
                    .map(Value::Number)
                    .map(StrictJsonValue)
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::String(value.into())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::String(value)))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Null))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictJsonValue(Value::Null))
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                <StrictJsonValue as Deserialize>::deserialize(deserializer)
            }

            fn visit_seq<A>(self, mut sequence: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let mut values = Vec::new();
                while let Some(StrictJsonValue(value)) = sequence.next_element()? {
                    values.push(value);
                }
                Ok(StrictJsonValue(Value::Array(values)))
            }

            fn visit_map<A>(self, mut object: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut values = serde_json::Map::new();
                while let Some(key) = object.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(Error::custom(format!("duplicate JSON object field: {key}")));
                    }
                    let StrictJsonValue(value) = object.next_value()?;
                    values.insert(key, value);
                }
                Ok(StrictJsonValue(Value::Object(values)))
            }
        }

        deserializer.deserialize_any(StrictValueVisitor)
    }
}

pub(crate) fn deserialize_unique_keys<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(UniqueKeyDeserializer::new(deserializer))
}

pub(crate) fn deserialize_non_null_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(UniqueKeyDeserializer::new(deserializer)).map(Some)
}

pub(crate) fn deserialize_non_empty_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let items = Vec::<T>::deserialize(UniqueKeyDeserializer::new(deserializer))?;
    if items.is_empty() {
        return Err(D::Error::custom("expected non-empty array"));
    }
    Ok(items)
}

pub(crate) fn deserialize_tagged_object<'de, D, H>(
    deserializer: D,
    handler: H,
) -> Result<H::Output, D::Error>
where
    D: Deserializer<'de>,
    H: TaggedDeserializer<'de>,
{
    struct TaggedObjectVisitor<H> {
        handler: H,
    }

    impl<'de, H> Visitor<'de> for TaggedObjectVisitor<H>
    where
        H: TaggedDeserializer<'de>,
    {
        type Value = H::Output;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object with a string \"type\" field")
        }

        fn visit_map<M>(self, map: M) -> Result<Self::Value, M::Error>
        where
            M: MapAccess<'de>,
        {
            let mut checked = UniqueKeyMapAccess {
                inner: map,
                seen: KeySet::new(),
            };
            let Some(first_key) = checked.next_key::<CowStr>()? else {
                return Err(M::Error::custom("RPC value has no string discriminator"));
            };

            if first_key.0.as_ref() == "type" {
                let DiscriminatorValue(tag) = checked.next_value()?;
                let prefixed = PrefixedMapAccess {
                    pending_key: Some("type"),
                    pending_val: Some(tag.clone()),
                    rest: checked,
                };
                return self
                    .handler
                    .deserialize_with_tag(tag.as_ref(), MapAccessDeserializer::new(prefixed));
            }

            let mut entries = serde_json::Map::new();
            let StrictJsonValue(first_value) = checked.next_value()?;
            entries.insert(first_key.0.into_owned(), first_value);
            while let Some(key) = checked.next_key::<String>()? {
                let StrictJsonValue(value) = checked.next_value()?;
                entries.insert(key, value);
            }
            let tag = entries
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| M::Error::custom("RPC value has no string discriminator"))?
                .to_owned();
            self.handler
                .deserialize_with_tag(&tag, UniqueKeyDeserializer::new(Value::Object(entries)))
                .map_err(M::Error::custom)
        }
    }

    deserializer.deserialize_map(TaggedObjectVisitor { handler })
}

struct DiscriminatorValue<'de>(Cow<'de, str>);

impl<'de> Deserialize<'de> for DiscriminatorValue<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DiscriminatorVisitor;

        impl<'de> Visitor<'de> for DiscriminatorVisitor {
            type Value = DiscriminatorValue<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string discriminator")
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
                Ok(DiscriminatorValue(Cow::Borrowed(value)))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(DiscriminatorValue(Cow::Owned(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(DiscriminatorValue(Cow::Owned(value)))
            }
        }

        deserializer
            .deserialize_str(DiscriminatorVisitor)
            .map_err(|_| D::Error::custom("RPC value has no string discriminator"))
    }
}

struct PrefixedMapAccess<'de, M> {
    pending_key: Option<&'static str>,
    pending_val: Option<Cow<'de, str>>,
    rest: UniqueKeyMapAccess<'de, M>,
}

impl<'de, M> MapAccess<'de> for PrefixedMapAccess<'de, M>
where
    M: MapAccess<'de>,
{
    type Error = M::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        if let Some(key) = self.pending_key.take() {
            return seed
                .deserialize(BorrowedStrDeserializer::new(key))
                .map(Some);
        }
        self.rest.next_key_seed(seed)
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        if let Some(value) = self.pending_val.take() {
            return match value {
                Cow::Borrowed(borrowed) => seed.deserialize(BorrowedStrDeserializer::new(borrowed)),
                Cow::Owned(owned) => seed.deserialize(StringDeserializer::new(owned)),
            };
        }
        self.rest.next_value_seed(seed)
    }
}

// History snapshots have 27 fields. Avoid building a hash table per message
// while still bounding linear scans for larger objects.
const INLINE_KEY_LIMIT: usize = 32;

enum KeySet<'de> {
    Inline(Vec<Cow<'de, str>>),
    Hashed(HashSet<Cow<'de, str>>),
}

impl<'de> KeySet<'de> {
    fn new() -> Self {
        Self::Inline(Vec::new())
    }

    fn insert(&mut self, key: Cow<'de, str>) -> bool {
        match self {
            Self::Inline(keys) => {
                if keys
                    .iter()
                    .any(|existing| existing.as_ref() == key.as_ref())
                {
                    return false;
                }
                if keys.len() < INLINE_KEY_LIMIT {
                    keys.push(key);
                    return true;
                }
                let mut set = HashSet::with_capacity(keys.len() * 2);
                for existing in keys.drain(..) {
                    set.insert(existing);
                }
                set.insert(key);
                *self = Self::Hashed(set);
                true
            }
            Self::Hashed(set) => set.insert(key),
        }
    }
}

struct CowStr<'de>(Cow<'de, str>);

impl<'de> Deserialize<'de> for CowStr<'de> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct CowStrVisitor;

        impl<'de> Visitor<'de> for CowStrVisitor {
            type Value = CowStr<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object key string")
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<Self::Value, E> {
                Ok(CowStr(Cow::Borrowed(value)))
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
                Ok(CowStr(Cow::Owned(value.to_owned())))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
                Ok(CowStr(Cow::Owned(value)))
            }
        }

        deserializer.deserialize_str(CowStrVisitor)
    }
}

pub(crate) struct UniqueKeyDeserializer<D> {
    inner: D,
}

impl<D> UniqueKeyDeserializer<D> {
    pub(crate) fn new(inner: D) -> Self {
        Self { inner }
    }
}

impl<'de, D> Deserializer<'de> for UniqueKeyDeserializer<D>
where
    D: Deserializer<'de>,
{
    type Error = D::Error;

    fn deserialize_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_any(UniqueKeyVisitor(visitor))
    }

    fn deserialize_bool<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_bool(visitor)
    }

    fn deserialize_i8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_i8(visitor)
    }

    fn deserialize_i16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_i16(visitor)
    }

    fn deserialize_i32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_i32(visitor)
    }

    fn deserialize_i64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_i64(visitor)
    }

    fn deserialize_u8<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_u8(visitor)
    }

    fn deserialize_u16<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_u16(visitor)
    }

    fn deserialize_u32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_u32(visitor)
    }

    fn deserialize_u64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_u64(visitor)
    }

    fn deserialize_f32<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_f32(visitor)
    }

    fn deserialize_f64<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_f64(visitor)
    }

    fn deserialize_char<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_char(visitor)
    }

    fn deserialize_str<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_str(visitor)
    }

    fn deserialize_string<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_string(visitor)
    }

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_bytes(visitor)
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_byte_buf(visitor)
    }

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_option(UniqueKeyVisitor(visitor))
    }

    fn deserialize_unit<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_unit(visitor)
    }

    fn deserialize_unit_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_unit_struct(name, visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner
            .deserialize_newtype_struct(name, UniqueKeyVisitor(visitor))
    }

    fn deserialize_seq<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_seq(UniqueKeyVisitor(visitor))
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_tuple(len, UniqueKeyVisitor(visitor))
    }

    fn deserialize_tuple_struct<V>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner
            .deserialize_tuple_struct(name, len, UniqueKeyVisitor(visitor))
    }

    fn deserialize_map<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_map(UniqueKeyVisitor(visitor))
    }

    fn deserialize_struct<V>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_map(UniqueKeyVisitor(visitor))
    }

    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner
            .deserialize_enum(name, variants, UniqueKeyVisitor(visitor))
    }

    fn deserialize_identifier<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_identifier(visitor)
    }

    fn deserialize_ignored_any<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner
            .deserialize_ignored_any(UniqueKeyVisitor(visitor))
    }
}

struct UniqueKeyVisitor<V>(V);

impl<'de, V> Visitor<'de> for UniqueKeyVisitor<V>
where
    V: Visitor<'de>,
{
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.expecting(formatter)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_bool(v)
    }

    fn visit_i8<E>(self, v: i8) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_i8(v)
    }

    fn visit_i16<E>(self, v: i16) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_i16(v)
    }

    fn visit_i32<E>(self, v: i32) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_i32(v)
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_i64(v)
    }

    fn visit_u8<E>(self, v: u8) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_u8(v)
    }

    fn visit_u16<E>(self, v: u16) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_u16(v)
    }

    fn visit_u32<E>(self, v: u32) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_u32(v)
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_u64(v)
    }

    fn visit_f32<E>(self, v: f32) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_f32(v)
    }

    fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_f64(v)
    }

    fn visit_char<E>(self, v: char) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_char(v)
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_str(v)
    }

    fn visit_borrowed_str<E>(self, v: &'de str) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_borrowed_str(v)
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_string(v)
    }

    fn visit_bytes<E>(self, v: &[u8]) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_bytes(v)
    }

    fn visit_borrowed_bytes<E>(self, v: &'de [u8]) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_borrowed_bytes(v)
    }

    fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_byte_buf(v)
    }

    fn visit_none<E>(self) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_none()
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        self.0.visit_some(UniqueKeyDeserializer::new(deserializer))
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E>
    where
        E: Error,
    {
        self.0.visit_unit()
    }

    fn visit_newtype_struct<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        self.0
            .visit_newtype_struct(UniqueKeyDeserializer::new(deserializer))
    }

    fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        self.0.visit_seq(UniqueKeySeqAccess(seq))
    }

    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        self.0.visit_map(UniqueKeyMapAccess {
            inner: map,
            seen: KeySet::new(),
        })
    }

    fn visit_enum<A>(self, data: A) -> Result<Self::Value, A::Error>
    where
        A: EnumAccess<'de>,
    {
        self.0.visit_enum(UniqueKeyEnumAccess(data))
    }
}

struct UniqueKeySeed<S>(S);

impl<'de, S> DeserializeSeed<'de> for UniqueKeySeed<S>
where
    S: DeserializeSeed<'de>,
{
    type Value = S::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        self.0.deserialize(UniqueKeyDeserializer::new(deserializer))
    }
}

struct UniqueKeyCaptureSeed<'a, 'de, S> {
    inner: S,
    seen: &'a mut KeySet<'de>,
}

impl<'a, 'de, S> DeserializeSeed<'de> for UniqueKeyCaptureSeed<'a, 'de, S>
where
    S: DeserializeSeed<'de>,
{
    type Value = S::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        let CowStr(key) = CowStr::deserialize(deserializer)?;
        match key {
            Cow::Borrowed(borrowed) => {
                if !self.seen.insert(Cow::Borrowed(borrowed)) {
                    return Err(D::Error::custom(format!(
                        "duplicate JSON object field: {borrowed}"
                    )));
                }
                self.inner
                    .deserialize(BorrowedStrDeserializer::new(borrowed))
            }
            Cow::Owned(owned) => {
                if !self.seen.insert(Cow::Owned(owned.clone())) {
                    return Err(D::Error::custom(format!(
                        "duplicate JSON object field: {owned}"
                    )));
                }
                self.inner.deserialize(StringDeserializer::new(owned))
            }
        }
    }
}

struct UniqueKeySeqAccess<A>(A);

impl<'de, A> SeqAccess<'de> for UniqueKeySeqAccess<A>
where
    A: SeqAccess<'de>,
{
    type Error = A::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        self.0.next_element_seed(UniqueKeySeed(seed))
    }

    fn size_hint(&self) -> Option<usize> {
        self.0.size_hint()
    }
}

struct UniqueKeyMapAccess<'de, M> {
    inner: M,
    seen: KeySet<'de>,
}

impl<'de, M> MapAccess<'de> for UniqueKeyMapAccess<'de, M>
where
    M: MapAccess<'de>,
{
    type Error = M::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        self.inner.next_key_seed(UniqueKeyCaptureSeed {
            inner: seed,
            seen: &mut self.seen,
        })
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        self.inner.next_value_seed(UniqueKeySeed(seed))
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct UniqueKeyEnumAccess<A>(A);

impl<'de, A> EnumAccess<'de> for UniqueKeyEnumAccess<A>
where
    A: EnumAccess<'de>,
{
    type Error = A::Error;
    type Variant = UniqueKeyVariantAccess<A::Variant>;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        self.0
            .variant_seed(UniqueKeySeed(seed))
            .map(|(val, variant)| (val, UniqueKeyVariantAccess(variant)))
    }
}

struct UniqueKeyVariantAccess<V>(V);

impl<'de, V> VariantAccess<'de> for UniqueKeyVariantAccess<V>
where
    V: VariantAccess<'de>,
{
    type Error = V::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        self.0.unit_variant()
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        self.0.newtype_variant_seed(UniqueKeySeed(seed))
    }

    fn tuple_variant<Vi>(self, len: usize, visitor: Vi) -> Result<Vi::Value, Self::Error>
    where
        Vi: Visitor<'de>,
    {
        self.0.tuple_variant(len, UniqueKeyVisitor(visitor))
    }

    fn struct_variant<Vi>(
        self,
        fields: &'static [&'static str],
        visitor: Vi,
    ) -> Result<Vi::Value, Self::Error>
    where
        Vi: Visitor<'de>,
    {
        self.0.struct_variant(fields, UniqueKeyVisitor(visitor))
    }
}
