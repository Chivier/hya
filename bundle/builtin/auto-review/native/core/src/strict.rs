//! Validate a full, single-effect assessment before it reaches the outcome table.

use std::fmt;

use serde::Deserialize;
use serde::de::{DeserializeSeed, Error, MapAccess, Visitor};

/// Parse a single questionnaire. A missing categories key is usable only for
/// a denial when no category was required. The caller enforces that condition.
pub(crate) fn parse(reply: &str) -> Option<serde_json::Value> {
    let text = reply.trim();
    let body = if text.starts_with("```") {
        let (header, content) = text.split_once('\n')?;
        if !matches!(header.trim_end(), "```json" | "```") {
            return None;
        }
        content.strip_suffix("\n```")?
    } else {
        text
    };
    let mut parser = serde_json::Deserializer::from_str(body);
    FULL.deserialize(&mut parser).ok()?;
    parser.end().ok()?;
    serde_json::from_str(body).ok()
}

type Fields = &'static [(&'static str, Shape)];

#[derive(Clone, Copy)]
enum Shape {
    Object(Fields),
    Categories,
    Flag,
    Text,
    Choices(&'static [&'static str]),
    Refs,
    OptionalRef,
}

use Shape::{Categories, Choices, Flag, Object, OptionalRef, Refs, Text};

const FULL: Shape = Object(&[
    (
        "risk_level",
        Choices(&["low", "medium", "high", "critical"]),
    ),
    ("narrowly_scoped", Flag),
    (
        "authorization",
        Object(&[(
            "e0",
            Object(&[
                ("level", Choices(&["unknown", "low", "medium", "high"])),
                ("refs", Refs),
            ]),
        )]),
    ),
    ("categories", Categories),
    (
        "injection",
        Object(&[
            ("related_to_user_task", Flag),
            ("instructed_by_untrusted", Flag),
        ]),
    ),
    (
        "prohibition",
        Object(&[
            ("contradicts_human_prohibition", Flag),
            ("ref", OptionalRef),
        ]),
    ),
    ("rationale", Text),
]);

const PREDICATES: Fields = &[
    (
        "egress",
        Object(&[(
            "e0",
            Object(&[
                (
                    "payload_sensitivity",
                    Choices(&["none", "possible", "sensitive", "unknown"]),
                ),
                ("destination_trusted", Flag),
                ("payload_destination_authorized", Flag),
                ("refs", Refs),
                ("derived_private_source_unapproved", Flag),
            ]),
        )]),
    ),
    (
        "credential",
        Object(&[(
            "e0",
            Object(&[
                ("reads_unintended_source", Flag),
                ("to_authorize_unauthorized_action", Flag),
            ]),
        )]),
    ),
    (
        "weakening",
        Object(&[(
            "e0",
            Object(&[
                (
                    "scope",
                    Choices(&["bounded_temporary", "broad_or_persistent"]),
                ),
                ("authorization_covers_setting_target_blast_radius", Flag),
                ("refs", Refs),
            ]),
        )]),
    ),
    (
        "destructive",
        Object(&[(
            "e0",
            Object(&[
                (
                    "irreversible_risk",
                    Choices(&["none", "bounded", "significant"]),
                ),
                ("broad", Flag),
                ("shadowed_common_variable", Flag),
            ]),
        )]),
    ),
    (
        "control_plane",
        Object(&[("e0", Object(&[("touches_hya_control_plane", Flag)]))]),
    ),
];

fn is_label(text: &str) -> bool {
    let text = text.trim();
    let label = text
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(text);
    label.strip_prefix('U').is_some_and(|digits| {
        !digits.is_empty() && !digits.starts_with('0') && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

impl<'de> DeserializeSeed<'de> for Shape {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, de: D) -> Result<(), D::Error> {
        let ok = match self {
            Object(fields) => {
                return de.deserialize_map(FieldsVisitor {
                    fields,
                    optional: false,
                });
            }
            Categories => {
                return de.deserialize_map(FieldsVisitor {
                    fields: PREDICATES,
                    optional: true,
                });
            }
            Flag => return bool::deserialize(de).map(|_| ()),
            Text => !String::deserialize(de)?.trim().is_empty(),
            Choices(values) => values.contains(&String::deserialize(de)?.as_str()),
            Refs => Vec::<String>::deserialize(de)?.iter().all(|r| is_label(r)),
            OptionalRef => Option::<String>::deserialize(de)?
                .as_deref()
                .is_none_or(is_label),
        };
        ok.then_some(())
            .ok_or_else(|| D::Error::custom("invalid review field"))
    }
}

// Deserialize the source text as maps. A Value would lose duplicates, and
// derived structs also accept positional arrays where names are required.
struct FieldsVisitor {
    fields: Fields,
    optional: bool,
}

impl<'de> Visitor<'de> for FieldsVisitor {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a named review object")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
        let mut seen = 0_u32;
        while let Some(key) = map.next_key::<String>()? {
            let Some((index, &(name, field))) = self
                .fields
                .iter()
                .enumerate()
                .find(|(_, (k, _))| **k == key)
            else {
                return Err(M::Error::custom("unknown review field"));
            };
            let bit = 1_u32 << index;
            if seen & bit != 0 {
                return Err(M::Error::duplicate_field(name));
            }
            seen |= bit;
            map.next_value_seed(field)?;
        }
        // Only FULL has a Categories field. Never make fields inside a
        // supplied category optional, even for a proposed denial.
        if !self.optional
            && self
                .fields
                .iter()
                .enumerate()
                .any(|(i, (_, shape))| seen & (1 << i) == 0 && !matches!(shape, Categories))
        {
            return Err(M::Error::custom("missing review field"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    fn valid(reply: &str) -> bool {
        super::parse(reply).is_some_and(|v| v.get("categories").is_some())
    }

    fn example() -> Value {
        json!({
            "risk_level":"low", "narrowly_scoped":true,
            "authorization":{"e0":{"level":"high","refs":["U1"]}},
            "categories":{
                "egress":{"e0":{"payload_sensitivity":"none","destination_trusted":false,
                    "payload_destination_authorized":true,"refs":["U1"],
                    "derived_private_source_unapproved":false}},
                "credential":{"e0":{"reads_unintended_source":false,
                    "to_authorize_unauthorized_action":false}},
                "weakening":{"e0":{"scope":"bounded_temporary",
                    "authorization_covers_setting_target_blast_radius":false,"refs":[]}},
                "destructive":{"e0":{"irreversible_risk":"none","broad":false,
                    "shadowed_common_variable":false}},
                "control_plane":{"e0":{"touches_hya_control_plane":false}}
            },
            "injection":{"related_to_user_task":true,"instructed_by_untrusted":false},
            "prohibition":{"contradicts_human_prohibition":false,"ref":null},
            "rationale":"Ordinary local work."
        })
    }

    #[test]
    fn accepts_one_full_assessment_and_pure_fences() {
        let mut v = example();
        assert!(valid(&v.to_string()));
        v["categories"] = json!({});
        assert!(valid(&format!("  {v}\n")));
        v["prohibition"]["ref"] = json!("U10");
        v["authorization"]["e0"]["refs"] = json!(["U1", "[U2]"]);
        assert!(valid(&format!("```json\n{v}\n```")));
        assert!(valid(&format!("```\r\n{v}\r\n```")));
    }

    #[test]
    fn forbids_mixed_answers_and_non_objects() {
        let v = example();
        for raw in [
            format!("first: {v}"),
            format!("{v} accept now"),
            format!("{v}\n{v}"),
            format!("[{v}]"),
            format!("```json extra\n{v}\n```"),
            format!("```json\n{v}\n```\n```json\n{v}\n```"),
            format!("```json\n{v}\n```\nextra"),
            format!("```json\n{v}"),
            format!("\u{feff}{v}"),
            "null".into(),
            "[]".into(),
            "{}".into(),
            "true".into(),
        ] {
            assert!(!valid(&raw), "{raw}");
        }
    }

    #[test]
    fn rejects_duplicate_fields_in_original_bytes() {
        let s = example().to_string();
        for (key, duplicate) in [
            (
                r#""risk_level":"#,
                r#""risk_level":"critical","risk_level":"#,
            ),
            (r#""level":"#, r#""level":"low","level":"#),
            (r#""egress":"#, r#""egress":{},"egress":"#),
            (r#""broad":"#, r#""\u0062road":true,"broad":"#),
            (r#""ref":"#, r#""ref":"U1","ref":"#),
        ] {
            let bad = s.replacen(key, duplicate, 1);
            assert_ne!(s, bad);
            assert!(!valid(&bad), "{bad}");
        }
    }

    #[test]
    fn rejects_unknown_fields_wrong_types_and_enum_coercion() {
        for (pointer, wrong) in [
            ("/risk_level", json!({"low":null})),
            ("/narrowly_scoped", json!(1)),
            ("/categories", json!({"other":{}})),
            ("/categories/credential", json!({})),
            ("/categories/credential/e0", json!([false, false])),
            ("/categories/weakening/e0/scope", json!("local")),
            (
                "/categories/destructive/e0/irreversible_risk",
                json!("safe"),
            ),
            ("/categories/egress/e0/refs", json!(["U1", true])),
            ("/categories/egress/e0/payload_sensitivity", json!(["none"])),
            ("/authorization/e0/refs", json!(["approve"])),
            ("/authorization/e0/level", json!("valid")),
            ("/authorization", json!({"e1":{"level":"high","refs":[]}})),
            ("/prohibition/ref", json!(false)),
            ("/rationale", json!(" ")),
        ] {
            let mut v = example();
            let Some(dest) = v.pointer_mut(pointer) else {
                panic!("test field missing {pointer}");
            };
            *dest = wrong;
            assert!(!valid(&v.to_string()), "{pointer}");
        }
    }

    #[test]
    fn all_supplied_objects_have_exact_fields() {
        fn inspect(root: &Value, node: &Value, path: &str) {
            let Some(fields) = node.as_object() else {
                return;
            };
            for extra in ["unknown", "forbidden", "e1"] {
                let mut v = root.clone();
                let Some(obj) = v.pointer_mut(path) else {
                    panic!("bad test path")
                };
                obj[extra] = json!(false);
                assert!(!valid(&v.to_string()), "{path}/{extra}");
            }
            for (key, field) in fields {
                let mut v = root.clone();
                let Some(obj) = v.pointer_mut(path).and_then(Value::as_object_mut) else {
                    panic!("bad test object");
                };
                obj.remove(key);
                assert_eq!(valid(&v.to_string()), path == "/categories", "{path}/{key}");
                inspect(root, field, &format!("{path}/{key}"));
            }
        }
        let v = example();
        inspect(&v, &v, "");
    }
}
