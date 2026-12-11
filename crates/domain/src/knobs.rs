//! Typed configuration structs with one definition per knob.
//!
//! `knobs!` declares a struct whose every field has a name, a type and a
//! default in exactly one place, and generates:
//!   * `Default` (the production defaults),
//!   * `merge(&mut self, &ParamMap)` — the one override path (lenient about
//!     JSON number/bool/string spellings, exactly like the old `float(...)`
//!     coercions), recording which keys the caller set explicitly,
//!   * `to_json()` — the defaults/current values for the dashboard, so HTML
//!     form defaults are never hand-copied again,
//!   * `KEYS` — the accepted knob names.

use serde_json::{Map, Value};

/// Raw parameter overrides as received from params files / the dashboard.
pub type ParamMap = Map<String, Value>;

/// Lenient scalar coercion shared by every knob type.
pub trait Knob: Sized {
    fn from_json(v: &Value) -> Option<Self>;
    fn to_json(&self) -> Value;
}

impl Knob for f64 {
    fn from_json(v: &Value) -> Option<Self> {
        match v {
            Value::Number(n) => n.as_f64(),
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
    fn to_json(&self) -> Value {
        serde_json::Number::from_f64(*self).map_or(Value::Null, Value::Number)
    }
}

impl Knob for bool {
    fn from_json(v: &Value) -> Option<Self> {
        match v {
            Value::Bool(b) => Some(*b),
            other => f64::from_json(other).map(|x| x > 0.0),
        }
    }
    fn to_json(&self) -> Value {
        Value::Bool(*self)
    }
}

impl Knob for String {
    fn from_json(v: &Value) -> Option<Self> {
        match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
    fn to_json(&self) -> Value {
        Value::String(self.clone())
    }
}

impl Knob for Option<f64> {
    fn from_json(v: &Value) -> Option<Self> {
        match v {
            Value::Null => Some(None),
            other => f64::from_json(other).map(Some),
        }
    }
    fn to_json(&self) -> Value {
        self.map_or(Value::Null, |x| x.to_json())
    }
}

/// Declare a knob struct.  See the module docs.
#[macro_export]
macro_rules! knobs {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            $( $(#[$fmeta:meta])* $field:ident : $ty:ty = $default:expr ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq)]
        pub struct $name {
            $( $(#[$fmeta])* pub $field: $ty, )*
        }

        impl Default for $name {
            fn default() -> Self {
                Self { $( $field: $default, )* }
            }
        }

        // Macro-generated for every knob struct; not every struct uses every
        // accessor (e.g. KEYS only feeds the contract tests of some).
        #[allow(dead_code)]
        impl $name {
            pub const KEYS: &'static [&'static str] = &[ $( stringify!($field) ),* ];

            /// Apply overrides; unknown keys are ignored (they may belong to
            /// another struct sharing the same params map), `null` values
            /// are skipped.  Returns the keys that were applied.
            pub fn merge(&mut self, params: &$crate::knobs::ParamMap) -> Vec<&'static str> {
                let mut applied = Vec::new();
                $(
                    if let Some(v) = params.get(stringify!($field)) {
                        if !v.is_null() {
                            if let Some(parsed) = <$ty as $crate::knobs::Knob>::from_json(v) {
                                self.$field = parsed;
                                applied.push(stringify!($field));
                            }
                        }
                    }
                )*
                applied
            }

            pub fn from_params(params: &$crate::knobs::ParamMap) -> Self {
                let mut s = Self::default();
                s.merge(params);
                s
            }

            pub fn to_json(&self) -> serde_json::Value {
                let mut m = serde_json::Map::new();
                $( m.insert(stringify!($field).to_string(),
                            $crate::knobs::Knob::to_json(&self.$field)); )*
                serde_json::Value::Object(m)
            }

            pub fn get_f64(&self, key: &str) -> Option<f64> {
                match key {
                    $( stringify!($field) => $crate::knobs::Knob::to_json(&self.$field).as_f64(), )*
                    _ => None,
                }
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                self.to_json().serialize(s)
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let m = $crate::knobs::ParamMap::deserialize(d)?;
                Ok(Self::from_params(&m))
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    crate::knobs! {
        pub struct Demo {
            a: f64 = 1.5,
            on: bool = true,
            src: String = "pool_all".to_string(),
        }
    }

    #[test]
    fn merge_is_lenient_and_reports_keys() {
        let mut d = Demo::default();
        let m = json!({"a": "2", "on": 0, "other": 3, "src": null});
        let applied = d.merge(m.as_object().unwrap_or(&super::ParamMap::new()));
        assert_eq!(d.a, 2.0);
        assert!(!d.on);
        assert_eq!(d.src, "pool_all");
        assert_eq!(applied, vec!["a", "on"]);
        assert_eq!(d.to_json()["a"], json!(2.0));
    }
}
