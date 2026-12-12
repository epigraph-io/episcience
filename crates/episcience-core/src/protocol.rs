use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A versioned lab protocol (SOP).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Protocol {
    pub id: Uuid,
    pub title: String,
    pub version: i32,
    pub authored_by: Uuid,
    pub steps: Vec<ProtocolStep>,
    pub equipment: Vec<String>,
    pub safety_notes: Option<String>,
    pub supersedes: Option<Uuid>,
    pub labels: Vec<String>,
    pub properties: serde_json::Value,
    pub content_hash: Vec<u8>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Structured section vocabulary for foundation-agent splicing. See
    /// [`ProtocolSections`]. Empty on legacy / unset rows.
    #[serde(default)]
    pub sections: ProtocolSections,
    /// The owning group (kernel `groups.id`) and who may read the row
    /// (`None` only for a legacy row before the one-shot re-own).
    pub owner_group_id: Option<Uuid>,
    pub visibility: Option<crate::synthesis::Visibility>,
}

/// A single step in a protocol.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProtocolStep {
    pub order: i32,
    pub instruction: String,
    #[serde(default)]
    pub duration_minutes: Option<f64>,
    #[serde(default)]
    pub temperature_c: Option<f64>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// Structured section vocabulary for a Protocol. Mirrors SciLink's
/// foundation-agent section set so downstream agents can splice
/// guidance at known decision points. All five named sections are
/// optional. Off-vocabulary keys submitted on `POST /protocols` are
/// preserved under `extras` and surfaced via a warning header.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ProtocolSections {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planning: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implementation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interpretation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation: Option<String>,
    /// Off-vocabulary keys submitted by clients. The API layer warns
    /// when populated but does not reject. Empty when no off-vocab keys
    /// were sent.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub extras: std::collections::HashMap<String, String>,
}

impl ProtocolSections {
    /// Build a `ProtocolSections` from an arbitrary JSON value (typically
    /// the raw `sections` field from a `POST /protocols` request body).
    /// Off-vocabulary keys move to `extras`; non-string values for known
    /// keys are dropped (no failure). Returns (parsed sections, list of
    /// off-vocab keys observed for warning purposes).
    pub fn from_value(v: &serde_json::Value) -> (Self, Vec<String>) {
        let mut s = Self::default();
        let mut off_vocab = Vec::new();
        if let serde_json::Value::Object(map) = v {
            for (k, val) in map {
                let text = val.as_str().map(String::from);
                match k.as_str() {
                    "overview" => s.overview = text,
                    "planning" => s.planning = text,
                    "implementation" => s.implementation = text,
                    "interpretation" => s.interpretation = text,
                    "validation" => s.validation = text,
                    _ => {
                        if let Some(t) = text {
                            s.extras.insert(k.clone(), t);
                            off_vocab.push(k.clone());
                        }
                    }
                }
            }
        }
        (s, off_vocab)
    }
}

/// Domain tag prefixed to the canonical bytes a protocol's `content_hash`
/// covers. A hash made under this tag covers every content field (see
/// [`ProtocolContent`]); rows written before it carry a hash of the steps
/// alone.
pub const PROTOCOL_HASH_DOMAIN: &str = "episcience.protocol.content.v2";

/// The content of one protocol version: exactly what its `content_hash`
/// attests. Every caller-supplied field is covered: title, steps,
/// equipment, safety notes, the superseded version, labels, properties and
/// sections. Not covered: who wrote it (`authored_by`, recorded separately),
/// server-assigned fields (id, version, timestamps), and the ownership pair
/// (owner group, visibility), which is governance, not content.
///
/// REST `POST /api/v1/eln/protocols` and MCP `propose_protocol` both hash
/// through [`ProtocolContent::content_hash`], so identical input gives an
/// identical hash on either surface.
#[derive(Debug, Clone, Copy)]
pub struct ProtocolContent<'a> {
    pub title: &'a str,
    pub steps: &'a [ProtocolStep],
    pub equipment: &'a [String],
    pub safety_notes: Option<&'a str>,
    pub supersedes: Option<Uuid>,
    pub labels: &'a [String],
    pub properties: &'a serde_json::Value,
    pub sections: &'a ProtocolSections,
}

impl ProtocolContent<'_> {
    /// The canonical serialisation: [`PROTOCOL_HASH_DOMAIN`], a NUL byte,
    /// then one JSON object of every covered field with the object keys
    /// sorted at every depth (so `properties` key order and the `HashMap`
    /// order of `sections.extras` cannot change the bytes) and no
    /// insignificant whitespace. `properties: null` is read as `{}`, the
    /// value both surfaces store for an absent object.
    pub fn canonical_bytes(&self) -> Vec<u8> {
        let doc = serde_json::json!({
            "title": self.title,
            "steps": self.steps,
            "equipment": self.equipment,
            "safety_notes": self.safety_notes,
            "supersedes": self.supersedes,
            "labels": self.labels,
            "properties": normalize_properties(self.properties.clone()),
            "sections": self.sections,
        });
        let mut out = Vec::with_capacity(256);
        out.extend_from_slice(PROTOCOL_HASH_DOMAIN.as_bytes());
        out.push(0);
        write_canonical_json(&doc, &mut out);
        out
    }

    /// BLAKE3 over [`Self::canonical_bytes`].
    pub fn content_hash(&self) -> [u8; 32] {
        epigraph_crypto::ContentHasher::hash(&self.canonical_bytes())
    }
}

/// A protocol's `properties` as stored: an absent (`null`) value becomes the
/// empty object.
pub fn normalize_properties(v: serde_json::Value) -> serde_json::Value {
    if v.is_null() {
        serde_json::Value::Object(Default::default())
    } else {
        v
    }
}

/// Compact JSON with object keys sorted (byte order) at every depth. Written
/// by hand rather than relying on `serde_json::Map` ordering, which turns to
/// insertion order when any crate in the build enables `preserve_order`.
fn write_canonical_json(v: &serde_json::Value, out: &mut Vec<u8>) {
    use serde_json::Value;
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            // Scalars have one serde_json spelling; strings are escaped.
            out.extend_from_slice(v.to_string().as_bytes());
        }
        Value::Array(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            out.push(b'{');
            for (i, (k, val)) in entries.into_iter().enumerate() {
                if i > 0 {
                    out.push(b',');
                }
                out.extend_from_slice(Value::String(k.clone()).to_string().as_bytes());
                out.push(b':');
                write_canonical_json(val, out);
            }
            out.push(b'}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn from_value_parses_all_five_named_sections() {
        let v = json!({
            "overview": "ov",
            "planning": "pl",
            "implementation": "im",
            "interpretation": "in",
            "validation": "va",
        });
        let (s, off) = ProtocolSections::from_value(&v);
        assert!(off.is_empty(), "no off-vocab keys expected");
        assert_eq!(s.overview.as_deref(), Some("ov"));
        assert_eq!(s.planning.as_deref(), Some("pl"));
        assert_eq!(s.implementation.as_deref(), Some("im"));
        assert_eq!(s.interpretation.as_deref(), Some("in"));
        assert_eq!(s.validation.as_deref(), Some("va"));
        assert!(s.extras.is_empty());
    }

    #[test]
    fn from_value_routes_off_vocab_to_extras_and_reports_keys() {
        let v = json!({
            "overview": "ok",
            "weird": "leftover",
            "another_extra": "value",
        });
        let (s, off) = ProtocolSections::from_value(&v);
        assert_eq!(s.overview.as_deref(), Some("ok"));
        assert_eq!(s.extras.get("weird").map(String::as_str), Some("leftover"));
        assert_eq!(
            s.extras.get("another_extra").map(String::as_str),
            Some("value")
        );
        // Off-vocab key reporting (order-independent).
        let mut sorted = off;
        sorted.sort();
        assert_eq!(
            sorted,
            vec!["another_extra".to_string(), "weird".to_string()]
        );
    }

    #[test]
    fn from_value_drops_non_string_known_keys_without_failing() {
        let v = json!({
            "overview": 42,
            "planning": "ok",
        });
        let (s, off) = ProtocolSections::from_value(&v);
        assert!(off.is_empty(), "non-string known key should not be flagged");
        assert!(s.overview.is_none(), "non-string overview dropped");
        assert_eq!(s.planning.as_deref(), Some("ok"));
    }

    #[test]
    fn default_roundtrips_through_json_as_empty_object() {
        let s = ProtocolSections::default();
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v, json!({}));
        let back: ProtocolSections = serde_json::from_value(v).unwrap();
        assert_eq!(back, s);
    }

    /// Owned values behind a [`ProtocolContent`], so each test can change
    /// one field and re-hash.
    #[derive(Clone)]
    struct Owned {
        title: String,
        steps: Vec<ProtocolStep>,
        equipment: Vec<String>,
        safety_notes: Option<String>,
        supersedes: Option<Uuid>,
        labels: Vec<String>,
        properties: serde_json::Value,
        sections: ProtocolSections,
    }

    impl Owned {
        fn base() -> Self {
            Owned {
                title: "anneal".into(),
                steps: vec![ProtocolStep {
                    order: 1,
                    instruction: "heat to 95C".into(),
                    duration_minutes: Some(5.0),
                    temperature_c: Some(95.0),
                    notes: None,
                }],
                equipment: vec!["thermocycler".into()],
                safety_notes: Some("hot block".into()),
                supersedes: None,
                labels: vec!["origami".into()],
                properties: json!({"buffer": "TAE-Mg", "nested": {"a": 1, "b": 2}}),
                sections: ProtocolSections::from_value(&json!({
                    "overview": "ov", "x-one": "1", "x-two": "2"
                }))
                .0,
            }
        }

        fn hash(&self) -> [u8; 32] {
            ProtocolContent {
                title: &self.title,
                steps: &self.steps,
                equipment: &self.equipment,
                safety_notes: self.safety_notes.as_deref(),
                supersedes: self.supersedes,
                labels: &self.labels,
                properties: &self.properties,
                sections: &self.sections,
            }
            .content_hash()
        }
    }

    /// Every caller-supplied field is covered: changing any ONE of them
    /// changes the hash. Kills a hash over the steps alone (the pre-fix
    /// shape) and any field dropped from the canonical document.
    #[test]
    fn changing_any_content_field_changes_the_hash() {
        let base = Owned::base();
        let h0 = base.hash();
        type Mutation = Box<dyn Fn(&mut Owned)>;
        let mutations: Vec<(&str, Mutation)> = vec![
            ("title", Box::new(|o| o.title.push('!'))),
            ("steps", Box::new(|o| o.steps[0].instruction.push('!'))),
            (
                "step temperature",
                Box::new(|o| o.steps[0].temperature_c = Some(94.0)),
            ),
            (
                "equipment",
                Box::new(|o| o.equipment.push("pipette".into())),
            ),
            ("safety_notes", Box::new(|o| o.safety_notes = None)),
            ("supersedes", Box::new(|o| o.supersedes = Some(Uuid::nil()))),
            ("labels", Box::new(|o| o.labels.push("x".into()))),
            (
                "properties",
                Box::new(|o| o.properties["buffer"] = json!("TBE")),
            ),
            (
                "nested properties",
                Box::new(|o| o.properties["nested"]["b"] = json!(3)),
            ),
            (
                "named section",
                Box::new(|o| o.sections.validation = Some("va".into())),
            ),
            (
                "extra section",
                Box::new(|o| {
                    o.sections.extras.insert("x-one".into(), "changed".into());
                }),
            ),
        ];
        for (name, mutate) in mutations {
            let mut m = base.clone();
            mutate(&mut m);
            assert_ne!(m.hash(), h0, "changing {name} must change the content hash");
        }
    }

    /// The hash is a function of the content, not of map order: the same
    /// properties written in another key order, and `sections.extras` (a
    /// `HashMap`) rebuilt with another insertion order, hash identically.
    /// `properties: null` and `{}` are the same stored value.
    #[test]
    fn the_hash_ignores_map_order_and_reads_null_properties_as_empty() {
        let a = Owned::base();
        let mut b = a.clone();
        b.properties =
            serde_json::from_str(r#"{"nested": {"b": 2, "a": 1}, "buffer": "TAE-Mg"}"#).unwrap();
        b.sections.extras = [("x-two", "2"), ("x-one", "1")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        assert_eq!(a.hash(), b.hash());

        let mut n = a.clone();
        n.properties = serde_json::Value::Null;
        let mut e = a.clone();
        e.properties = json!({});
        assert_eq!(n.hash(), e.hash());
        assert_ne!(n.hash(), a.hash());
    }

    /// The canonical bytes are sorted, compact JSON after the domain tag.
    #[test]
    fn canonical_bytes_are_domain_tagged_sorted_compact_json() {
        let o = Owned::base();
        let bytes = ProtocolContent {
            title: &o.title,
            steps: &o.steps,
            equipment: &o.equipment,
            safety_notes: o.safety_notes.as_deref(),
            supersedes: o.supersedes,
            labels: &o.labels,
            properties: &o.properties,
            sections: &o.sections,
        }
        .canonical_bytes();
        let prefix = format!("{PROTOCOL_HASH_DOMAIN}\0");
        assert!(bytes.starts_with(prefix.as_bytes()));
        let body = std::str::from_utf8(&bytes[prefix.len()..]).unwrap();
        assert!(
            !body.contains("\": ") && !body.contains(", "),
            "compact: {body}"
        );
        let keys = [
            "\"equipment\"",
            "\"labels\"",
            "\"properties\"",
            "\"safety_notes\"",
            "\"sections\"",
            "\"steps\"",
            "\"supersedes\"",
            "\"title\"",
        ];
        let pos: Vec<usize> = keys.iter().map(|k| body.find(k).unwrap()).collect();
        assert!(pos.windows(2).all(|w| w[0] < w[1]), "{body}");
        assert!(body.contains(r#"{"a":1,"b":2}"#), "{body}");
    }
}
