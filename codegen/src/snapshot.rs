use super::compiler::generate;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub(super) type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub format_version: u32,
    pub protocol: String,
    pub version: Value,
    pub help: Value,
    pub creators: Value,
}

#[derive(Clone, Debug)]
pub struct Method {
    pub name: String,
    pub input: Value,
    pub output: Value,
}

#[derive(Clone, Debug, Serialize)]
pub struct Manifest {
    pub api_revision: u64,
    pub fingerprint: String,
    pub methods: usize,
    pub flavors: usize,
    pub block_events: usize,
    /// Deliberately unconstrained/absent schema, NOT an unsupported-schema fallback.
    pub opaque_paths: Vec<String>,
}

pub(super) fn array<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    v.get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing array {key}"))
}

pub(super) fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string {key}"))
}

fn insert<T>(map: &mut BTreeMap<String, T>, key: String, value: T) -> Result<()> {
    if map.insert(key.clone(), value).is_some() {
        return Err(format!("duplicate contract/name: {key}"));
    }
    Ok(())
}

fn method_schema(method: &Value, key: &str, name: &str) -> Result<Value> {
    if let Some(schema) = method.get(key) {
        return Ok(schema.clone());
    }
    let intentionally_dynamic = matches!(
        (name, key),
        ("help.all", "input_schema" | "output_schema")
            | ("block.method" | "session.help", "output_schema")
    );
    if intentionally_dynamic {
        Ok(json!({}))
    } else {
        Err(format!(
            "{name}: missing {key}; refusing silent untyped fallback"
        ))
    }
}

impl Snapshot {
    pub fn revision(&self) -> Result<u64> {
        if self.format_version != 1 || self.protocol != "rex.control.v1" {
            return Err("unsupported snapshot format or wire protocol".into());
        }
        self.version
            .get("api_revision")
            .and_then(Value::as_u64)
            .filter(|n| *n <= u32::MAX as u64)
            .ok_or_else(|| "invalid api_revision".into())
    }

    pub fn methods(&self) -> Result<BTreeMap<String, Method>> {
        self.revision()?;
        let mut out = BTreeMap::new();
        for m in array(&self.help, "methods")? {
            let name = text(m, "name")?.to_string();
            if m.pointer("/invoke/method").and_then(Value::as_str) != Some(&name) {
                return Err(format!("{name}: unsupported invocation shape"));
            }
            let input = method_schema(m, "input_schema", &name)?;
            let output = method_schema(m, "output_schema", &name)?;
            insert(
                &mut out,
                name.clone(),
                Method {
                    name,
                    input,
                    output,
                },
            )?;
        }
        for c in array(&self.help, "block_types")? {
            let creator = text(c, "creator")?;
            for m in array(c, "methods")? {
                let name = text(m.get("invoke").ok_or("missing invoke")?, "method")?.to_string();
                if name != format!("{creator}.{}", text(m, "name")?) {
                    return Err(format!("{name}: block invocation mismatch"));
                }
                let args = m
                    .get("args_schema")
                    .cloned()
                    .ok_or_else(|| format!("{name}: missing args_schema"))?;
                let output = m
                    .get("output_schema")
                    .cloned()
                    .ok_or_else(|| format!("{name}: missing output_schema"))?;
                insert(
                    &mut out,
                    name.clone(),
                    Method {
                        name,
                        input: json!({
                            "type":"object", "properties":{
                                "session_id":{"type":"string"}, "block_id":{"type":"string"}, "args":args
                            }, "required":["session_id","block_id","args"], "additionalProperties":false
                        }),
                        output,
                    },
                )?;
            }
        }
        Ok(out)
    }

    /// Contract-only view: documentation/order/version labels don't trigger schema drift.
    pub fn contracts(&self) -> Result<BTreeMap<String, Value>> {
        let mut out = BTreeMap::new();
        for (name, m) in self.methods()? {
            insert(
                &mut out,
                format!("method/{name}/request"),
                strip_docs(&m.input),
            )?;
            insert(
                &mut out,
                format!("method/{name}/response"),
                strip_docs(&m.output),
            )?;
        }
        for c in array(&self.creators, "creators")? {
            let name = text(c, "name")?;
            for f in array(c, "flavors")? {
                insert(
                    &mut out,
                    format!("flavor/{}", text(f, "flavor")?),
                    strip_docs(f.get("options_schema").ok_or("missing options_schema")?),
                )?;
            }
            if let Some(events) = c.pointer("/api/events").and_then(Value::as_object) {
                for (event, schema) in events {
                    insert(
                        &mut out,
                        format!("event/{name}/{event}"),
                        strip_docs(schema),
                    )?;
                }
            }
        }
        Ok(out)
    }

    pub fn fingerprint(&self) -> Result<String> {
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&self.contracts()?).map_err(|e| e.to_string())?)
        ))
    }
}

pub(super) fn strip_docs(v: &Value) -> Value {
    // Operate only on schema positions: a property NAMED description/title must survive.
    let Some(obj) = v.as_object() else {
        return v.clone();
    };
    let mut result = obj.clone();
    for key in ["description", "title", "$comment", "examples"] {
        result.remove(key);
    }
    if let Some(props) = result.get_mut("properties").and_then(Value::as_object_mut) {
        for schema in props.values_mut() {
            *schema = strip_docs(schema);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(schema) = result.get_mut(key)
            && schema.is_object()
        {
            *schema = strip_docs(schema);
        }
    }
    if let Some(arms) = result.get_mut("anyOf").and_then(Value::as_array_mut) {
        for arm in arms {
            *arm = strip_docs(arm);
        }
    }

    // Required/enum order is not meaningful.
    for key in ["required", "enum"] {
        if let Some(items) = result.get_mut(key).and_then(Value::as_array_mut) {
            items.sort_by_key(Value::to_string);
        }
    }
    Value::Object(result)
}

#[derive(Debug, Serialize)]
pub struct Drift {
    pub old_revision: u64,
    pub new_revision: u64,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
    pub needs_review: bool,
}

pub fn compare(old: &Snapshot, new: &Snapshot) -> Result<Drift> {
    // Refuse comparison against snapshots the compiler cannot actually handle.
    generate(old)?;
    generate(new)?;
    let a = old.contracts()?;
    let b = new.contracts()?;
    let added = b.keys().filter(|k| !a.contains_key(*k)).cloned().collect();
    let removed: Vec<_> = a.keys().filter(|k| !b.contains_key(*k)).cloned().collect();
    let changed: Vec<_> = a
        .iter()
        .filter(|(k, v)| b.get(*k).is_some_and(|n| n != *v))
        .map(|(k, _)| k.clone())
        .collect();
    let needs_review =
        !removed.is_empty() || !changed.is_empty() || old.revision()? != new.revision()?;
    Ok(Drift {
        old_revision: old.revision()?,
        new_revision: new.revision()?,
        added,
        removed,
        changed,
        needs_review,
    })
}
