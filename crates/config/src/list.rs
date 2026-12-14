//! Lua uses one table type for both lists and maps, told apart only by which
//! keys a table holds. An empty table holds none, and serde-based conversion of
//! Lua values reads it as an empty map. That is true of mlua's serde support,
//! and of conversions that first encode the table as JSON, such as shingetsu's
//! `SerdeLua`. A config field that expects a list would then reject `{}`, even
//! though an empty list is a meaningful value for it. These helpers accept an
//! empty map in place of an empty list. A non-empty map is still an error.
//!
//! A field converted via `Vec<T>`'s `FromLua` impl does not need these helpers:
//! that conversion never sees `{}` as a map.

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use std::fmt;
use std::marker::PhantomData;

fn deserialize_list<'de, D, C>(deserializer: D) -> Result<C, D::Error>
where
    D: Deserializer<'de>,
    C: Default + Extend<C::Item> + IntoIterator,
    C::Item: Deserialize<'de>,
{
    deserializer.deserialize_any(ListVisitor(PhantomData))
}

/// Deserializes an optional list, accepting an empty Lua table as an empty
/// list. The list can be any collection that can be extended item by item,
/// such as `Vec` or `SmallVec`.  Use with
/// `#[serde(default, deserialize_with = "config::deserialize_optional_list")]`.
pub fn deserialize_optional_list<'de, D, C>(deserializer: D) -> Result<Option<C>, D::Error>
where
    D: Deserializer<'de>,
    C: Default + Extend<C::Item> + IntoIterator,
    C::Item: Deserialize<'de>,
{
    deserialize_list(deserializer).map(Some)
}

struct ListVisitor<C>(PhantomData<C>);

impl<'de, C> Visitor<'de> for ListVisitor<C>
where
    C: Default + Extend<C::Item> + IntoIterator,
    C::Item: Deserialize<'de>,
{
    type Value = C;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a list")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut result = C::default();
        while let Some(item) = seq.next_element()? {
            result.extend(std::iter::once(item));
        }
        Ok(result)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        match map.next_key::<serde::de::IgnoredAny>()? {
            None => Ok(C::default()),
            Some(_) => Err(serde::de::Error::invalid_type(
                serde::de::Unexpected::Map,
                &self,
            )),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use mlua::{Lua, LuaSerdeExt};
    use serde::Deserialize;

    #[derive(Deserialize, Debug, PartialEq)]
    struct Params {
        #[serde(default, deserialize_with = "deserialize_optional_list")]
        items: Option<Vec<String>>,
    }

    fn parse(lua_expr: &str) -> mlua::Result<Params> {
        let lua = Lua::new();
        let value: mlua::Value = lua.load(lua_expr).eval()?;
        lua.from_value(value)
    }

    #[test]
    fn list() {
        k9::assert_equal!(
            parse("{ items = { 'a', 'b' } }").unwrap(),
            Params {
                items: Some(vec!["a".to_string(), "b".to_string()])
            }
        );
    }

    #[test]
    fn empty_table() {
        k9::assert_equal!(
            parse("{ items = {} }").unwrap(),
            Params {
                items: Some(vec![])
            }
        );
    }

    #[test]
    fn absent() {
        k9::assert_equal!(parse("{}").unwrap(), Params { items: None });
    }

    #[test]
    fn non_empty_map() {
        parse("{ items = { a = 'b' } }").unwrap_err();
    }

    #[test]
    fn empty_json_object() {
        k9::assert_equal!(
            serde_json::from_str::<Params>(r#"{"items": {}}"#).unwrap(),
            Params {
                items: Some(vec![])
            }
        );
        k9::assert_equal!(
            serde_json::from_str::<Params>(r#"{"items": ["a"]}"#).unwrap(),
            Params {
                items: Some(vec!["a".to_string()])
            }
        );
        serde_json::from_str::<Params>(r#"{"items": {"a": "b"}}"#).unwrap_err();
    }
}
