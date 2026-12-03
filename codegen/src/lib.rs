//! Fail-closed Rex JSON-schema compiler, validator, and conservative drift checker.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

mod semantic;

type Result<T> = std::result::Result<T, String>;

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

fn array<'a>(v: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    v.get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("missing array {key}"))
}

fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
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

fn strip_docs(v: &Value) -> Value {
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

const KEYS: &[&str] = &[
    "type",
    "description",
    "title",
    "$comment",
    "examples",
    "properties",
    "required",
    "additionalProperties",
    "items",
    "minimum",
    "maximum",
    "minItems",
    "maxItems",
    "enum",
    "const",
    "anyOf",
    "$anchor",
    "$ref",
    "format",
    "default",
];

fn types(s: &Value) -> Result<Vec<String>> {
    match s.get("type") {
        None => Ok(vec![]),
        Some(Value::String(t)) => Ok(vec![t.clone()]),
        Some(Value::Array(ts)) => ts
            .iter()
            .map(|t| {
                t.as_str()
                    .map(str::to_owned)
                    .ok_or("non-string type".into())
            })
            .collect(),
        _ => Err("invalid type declaration".into()),
    }
}

// Split bare type sets inside an anyOf into the same disjoint branches used
// for checking and code generation. Constrained type sets still fail closed.
fn any_of_branches(arms: &Value) -> Result<Vec<Value>> {
    let arms = arms
        .as_array()
        .filter(|a| !a.is_empty())
        .ok_or("anyOf must be a nonempty array")?;
    let mut branches = Vec::new();
    for arm in arms {
        let ts = types(arm)?;
        if ts.len() <= 1 {
            branches.push(arm.clone());
        } else {
            let obj = arm.as_object().ok_or("expected anyOf schema object")?;
            if obj
                .keys()
                .any(|k| !["type", "description", "title", "$comment"].contains(&k.as_str()))
            {
                return Err("unsupported constrained type set in anyOf".into());
            }
            for t in ts {
                let mut branch = arm.clone();
                branch["type"] = Value::String(t);
                branches.push(branch);
            }
        }
    }
    Ok(branches)
}

fn check_schema(
    s: &Value,
    path: &str,
    anchors: &mut BTreeMap<String, Value>,
    refs: &mut Vec<String>,
    opaque: &mut Vec<String>,
) -> Result<()> {
    let obj = s
        .as_object()
        .ok_or_else(|| format!("{path}: expected schema object; boolean schemas not supported"))?;
    for k in obj.keys() {
        if !KEYS.contains(&k.as_str()) {
            return Err(format!("{path}: unsupported JSON Schema keyword `{k}`"));
        }
    }
    let ts = types(s).map_err(|e| format!("{path}: {e}"))?;
    if ts.iter().collect::<BTreeSet<_>>().len() != ts.len() {
        return Err(format!("{path}: duplicate type"));
    }
    for t in &ts {
        if ![
            "null", "object", "array", "string", "integer", "number", "boolean",
        ]
        .contains(&t.as_str())
        {
            return Err(format!("{path}: unsupported type {t}"));
        }
    }
    if ts.iter().filter(|t| t.as_str() != "null").count() > 1 {
        return Err(format!(
            "{path}: only nullable type unions supported; use disjoint anyOf"
        ));
    }
    if let Some(a) = s.get("$anchor") {
        let a = a.as_str().ok_or("anchor must be string")?;
        if let Some(old) = anchors.insert(format!("#{a}"), s.clone())
            && old != *s
        {
            return Err(format!("{path}: conflicting anchor #{a}"));
        }
    }
    if let Some(r) = s.get("$ref") {
        let r = r.as_str().ok_or("ref must be string")?;
        if !r.starts_with('#') {
            return Err(format!("{path}: external references forbidden"));
        }
        if obj
            .keys()
            .any(|k| !["$ref", "description", "title", "$comment"].contains(&k.as_str()))
        {
            return Err(format!("{path}: unsupported $ref siblings"));
        }
        refs.push(r.into());
        return Ok(());
    }
    if let Some(value) = s.get("const") {
        if value != &Value::Bool(false)
            || obj
                .keys()
                .any(|k| !["const", "description", "title", "$comment"].contains(&k.as_str()))
        {
            return Err(format!("{path}: only bare const false is supported"));
        }
        return Ok(());
    }
    if let Some(arms) = s.get("anyOf") {
        if obj
            .keys()
            .any(|k| !["anyOf", "description", "title", "$comment"].contains(&k.as_str()))
        {
            return Err(format!("{path}: unsupported anyOf siblings"));
        }
        let arms = any_of_branches(arms).map_err(|e| format!("{path}: {e}"))?;
        let mut kinds = BTreeSet::new();
        for (i, arm) in arms.iter().enumerate() {
            check_schema(arm, &format!("{path}/anyOf/{i}"), anchors, refs, opaque)?;
            let ts = types(arm)?;
            let kind = match ts.as_slice() {
                [kind] if kind == "integer" => "number",
                [kind] => kind,
                [] if arm.get("const") == Some(&Value::Bool(false)) => "boolean",
                _ => return Err(format!("{path}: anyOf branch has no single JSON type")),
            };
            if !kinds.insert(kind.to_owned()) {
                return Err(format!(
                    "{path}: anyOf branches must have disjoint JSON types"
                ));
            }
        }
        return Ok(());
    }
    let kind = ts.iter().find(|t| t.as_str() != "null").map(String::as_str);
    if kind.is_none() && ts.is_empty() {
        if obj.keys().any(|k| {
            !["description", "title", "$comment", "examples", "default"].contains(&k.as_str())
        }) {
            return Err(format!("{path}: constraints without a supported type"));
        }
        opaque.push(path.into());
        return Ok(());
    }
    for (key, valid) in [
        ("properties", "object"),
        ("required", "object"),
        ("additionalProperties", "object"),
        ("items", "array"),
        ("minItems", "array"),
        ("maxItems", "array"),
        ("minimum", "numeric"),
        ("maximum", "numeric"),
        ("format", "string"),
        ("enum", "string"),
    ] {
        if s.get(key).is_some()
            && !(kind == Some(valid)
                || valid == "numeric" && matches!(kind, Some("integer" | "number")))
        {
            return Err(format!("{path}: {key} not supported on this type"));
        }
    }
    if let Some(e) = s.get("enum") {
        let values = e
            .as_array()
            .filter(|a| !a.is_empty())
            .ok_or("enum must be nonempty array")?;
        let mut seen = BTreeSet::new();
        for v in values {
            let v = v.as_str().ok_or("only string enums supported")?;
            if !seen.insert(v) {
                return Err(format!("{path}: duplicate enum value"));
            }
        }
    }
    if let Some(f) = s.get("format")
        && f.as_str() != Some("date-time")
    {
        return Err(format!("{path}: unsupported format {f}"));
    }
    for k in ["minimum", "maximum"] {
        if let Some(n) = s.get(k)
            && !n.is_number()
        {
            return Err(format!("{path}: invalid {k}"));
        }
    }
    for k in ["minItems", "maxItems"] {
        if let Some(n) = s.get(k)
            && n.as_u64().is_none()
        {
            return Err(format!("{path}: invalid {k}"));
        }
    }
    if s.get("minimum")
        .zip(s.get("maximum"))
        .is_some_and(|(a, b)| a.as_f64() > b.as_f64())
    {
        return Err(format!("{path}: reversed numeric bounds"));
    }
    if s.get("minItems")
        .zip(s.get("maxItems"))
        .is_some_and(|(a, b)| a.as_u64() > b.as_u64())
    {
        return Err(format!("{path}: reversed array bounds"));
    }
    if kind == Some("object") {
        let empty = serde_json::Map::new();
        let props = match s.get("properties") {
            None => &empty,
            Some(p) => p.as_object().ok_or("properties must be object")?,
        };
        if let Some(r) = s.get("required") {
            let mut seen = BTreeSet::new();
            for k in r.as_array().ok_or("required must be array")? {
                let k = k.as_str().ok_or("required must contain strings")?;
                if !props.contains_key(k) || !seen.insert(k) {
                    return Err(format!("{path}: invalid required property {k}"));
                }
            }
        }
        for (k, v) in props {
            check_schema(v, &format!("{path}/properties/{k}"), anchors, refs, opaque)?;
        }
        if let Some(add) = s.get("additionalProperties")
            && !add.is_boolean()
        {
            check_schema(
                add,
                &format!("{path}/additionalProperties"),
                anchors,
                refs,
                opaque,
            )?;
        }
    }
    if kind == Some("array") {
        check_schema(
            s.get("items")
                .ok_or_else(|| format!("{path}: array missing items"))?,
            &format!("{path}/items"),
            anchors,
            refs,
            opaque,
        )?;
    }
    Ok(())
}

fn checked(s: &Value, path: &str, opaque: &mut Vec<String>) -> Result<BTreeMap<String, Value>> {
    let mut anchors = BTreeMap::new();
    let mut refs = vec![];
    check_schema(s, path, &mut anchors, &mut refs, opaque)?;
    for r in refs {
        if !anchors.contains_key(&r) {
            return Err(format!("{path}: unresolved local reference {r}"));
        }
    }
    Ok(anchors)
}

/// Rust type stem for a method, flavor, or block event.
///
/// `com.superlogical.<creator>.<item>` becomes `Rex<Item>`: the vendor and creator segments are
/// dropped. Every other name keeps its full path, so third-party creators stay distinguishable.
/// Two items that map to the same stem fail generation (see the collision checks) rather than
/// being disambiguated silently.
fn type_stem(name: &str) -> String {
    match name
        .strip_prefix("com.superlogical.")
        .and_then(|rest| rest.split_once('.'))
    {
        // FS and terminal both offer download/upload. Keep existing terminal
        // names while qualifying the new FS methods by creator.
        Some(("fs", item)) if item != "fs" => format!("RexFs{}", pascal(item)),
        Some((_creator, item)) => format!("Rex{}", pascal(item)),
        None => pascal(name),
    }
}

fn pascal(s: &str) -> String {
    let mut out = String::new();
    let mut upper = true;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            if upper {
                out.push(c.to_ascii_uppercase());
                upper = false;
            } else {
                out.push(c);
            }
        } else {
            upper = true;
        }
    }
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, 'N');
    }
    if out == "Self" {
        out.push_str("Value");
    }
    out
}

fn field(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() || out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert_str(0, "n_");
    }
    if out.chars().all(|c| c == '_') {
        out.insert_str(0, "field");
    }

    // Suffix instead of raw id: self/Self/crate/super cannot be raw identifiers.
    if [
        "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn",
        "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
        "return", "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe",
        "use", "where", "while", "async", "await", "dyn", "abstract", "become", "box", "do",
        "final", "macro", "override", "priv", "typeof", "unsized", "virtual", "yield", "try",
        "gen",
    ]
    .contains(&out.as_str())
    {
        out.push('_');
    }
    out
}

fn parameter(ty: &str, name: &str) -> (String, String) {
    if matches!(
        ty,
        "String"
            | "crate::Integer"
            | "crate::SessionId"
            | "crate::BlockId"
            | "crate::Uid"
            | "crate::Gid"
            | "crate::Pid"
    ) || ty.starts_with("Option<")
    {
        (format!("{name}: impl Into<{ty}>"), format!("{name}.into()"))
    } else {
        (format!("{name}: {ty}"), name.into())
    }
}

fn constructors(name: &str, fields: &[(String, String, bool)], open: bool) -> String {
    let required: Vec<_> = fields.iter().filter(|(_, _, required)| *required).collect();
    let parameters = required
        .iter()
        .map(|(field, ty, _)| parameter(ty, field).0)
        .collect::<Vec<_>>()
        .join(", ");
    let mut code = format!("impl {name} {{\n");
    if required.len() > 7 {
        code.push_str("#[allow(clippy::too_many_arguments)]\n");
    }
    code.push_str(&format!("pub fn new({parameters}) -> Self {{\nSelf {{\n"));
    for (field, ty, required) in fields {
        let value = if *required {
            parameter(ty, field).1
        } else {
            "crate::Field::Missing".into()
        };
        if &value == field {
            code.push_str(&format!("{field},\n"));
        } else {
            code.push_str(&format!("{field}: {value},\n"));
        }
    }
    if open {
        code.push_str("additional_fields: std::collections::BTreeMap::new(),\n");
    }
    code.push_str("}\n}\n\n");
    for (field, ty, required) in fields {
        if *required {
            continue;
        }
        let (parameter, value) = parameter(ty, "value");
        code.push_str(&format!("#[must_use]\npub fn with_{field}(mut self, {parameter}) -> Self {{\nself.{field} = crate::Field::Present({value});\nself\n}}\n\n"));
        code.push_str(&format!("#[must_use]\npub fn without_{field}(mut self) -> Self {{\nself.{field} = crate::Field::Missing;\nself\n}}\n\n"));
    }
    code.push_str("}\n\n");
    if required.is_empty() {
        code.push_str(&format!(
            "impl Default for {name} {{\nfn default() -> Self {{Self::new()}}\n}}\n\n"
        ));
    }
    code
}

#[derive(Default)]
struct Compiler {
    defs: BTreeMap<String, String>,
    used: BTreeMap<String, Value>,
    anchors: BTreeMap<String, String>,
}

impl Compiler {
    fn root(&mut self, s: &Value, name: &str) -> Result<String> {
        self.anchors.clear();
        self.collect_anchors(s, name)?;
        let ty = self.ty(s, name)?;
        if ty != name {
            self.add(name, s, format!("pub type {name} = {ty};\n"))?;
        }
        Ok(name.into())
    }

    fn collect_anchors(&mut self, s: &Value, name: &str) -> Result<()> {
        if let Some(a) = s.get("$anchor").and_then(Value::as_str) {
            self.anchors.entry(format!("#{a}")).or_insert(name.into());
        }
        if let Some(props) = s.get("properties").and_then(Value::as_object) {
            for (k, v) in props {
                self.collect_anchors(v, &format!("{name}{}", pascal(k)))?;
            }
        }
        if let Some(v) = s.get("items") {
            self.collect_anchors(v, &format!("{name}Item"))?;
        }
        if let Some(v) = s.get("additionalProperties").filter(|v| v.is_object()) {
            self.collect_anchors(v, &format!("{name}Extra"))?;
        }
        if let Some(arms) = s.get("anyOf") {
            for (i, v) in any_of_branches(arms)?.iter().enumerate() {
                self.collect_anchors(v, &format!("{name}Variant{i}"))?;
            }
        }
        Ok(())
    }

    fn add(&mut self, name: &str, s: &Value, code: String) -> Result<()> {
        if let Some(old) = self.used.get(name) {
            if old != s {
                return Err(format!("Rust type name collision: {name}"));
            }
            return Ok(());
        }
        self.used.insert(name.into(), s.clone());
        self.defs.insert(name.into(), code);
        Ok(())
    }

    fn ty(&mut self, s: &Value, name: &str) -> Result<String> {
        if let Some(r) = s.get("$ref").and_then(Value::as_str) {
            return Ok(format!(
                "Box<{}>",
                self.anchors
                    .get(r)
                    .ok_or_else(|| format!("unresolved anchor {r}"))?
            ));
        }
        let derive = "#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]\n";
        if s.get("const") == Some(&Value::Bool(false)) {
            return Ok("crate::False".into());
        }
        if let Some(arms) = s.get("anyOf") {
            let mut code = format!("{derive}#[serde(untagged)]\npub enum {name} {{\n");
            for (i, arm) in any_of_branches(arms)?.iter().enumerate() {
                let ty = self.ty(arm, &format!("{name}Variant{i}"))?;
                code.push_str(&format!("Variant{i}({ty}),\n"));
            }
            code.push_str("}\n");
            self.add(name, s, code)?;
            return Ok(name.into());
        }
        let ts = types(s)?;
        let nullable = ts.iter().any(|s| s == "null");
        let inner = match ts.iter().find(|s| s.as_str() != "null").map(String::as_str) {
            None => {
                if nullable {
                    "()".into()
                } else {
                    "serde_json::Value".into()
                }
            }
            Some("string") => {
                if let Some(values) = s.get("enum").and_then(Value::as_array) {
                    let mut seen = BTreeSet::new();
                    let mut code = format!("{derive}pub enum {name} {{\n");
                    for v in values {
                        let v = v.as_str().unwrap();
                        let n = pascal(v);
                        if !seen.insert(n.clone()) {
                            return Err(format!("{name}: enum variant collision for {v}"));
                        }
                        code.push_str(&format!("#[serde(rename = {v:?})]\n{n},\n"));
                    }
                    code.push_str("}\n");
                    self.add(name, s, code)?;
                    name.into()
                } else {
                    "String".into()
                }
            }
            Some("integer") => {
                if s.get("minimum")
                    .and_then(Value::as_f64)
                    .is_some_and(|n| n >= 0.0)
                {
                    "u64".into()
                } else {
                    "crate::Integer".into()
                }
            }
            Some("number") => "f64".into(),
            Some("boolean") => "bool".into(),
            Some("array") => format!("Vec<{}>", self.ty(&s["items"], &format!("{name}Item"))?),
            Some("object") => {
                let props = s.get("properties").and_then(Value::as_object);
                let closed = s.get("additionalProperties") == Some(&Value::Bool(false));
                let mut code = derive.to_string();
                if closed {
                    code.push_str("#[serde(deny_unknown_fields)]\n");
                }
                code.push_str(&format!("pub struct {name} {{\n"));
                let mut seen = BTreeSet::new();
                let mut constructor_fields = Vec::new();
                if let Some(props) = props {
                    for (k, v) in props {
                        let f = field(k);
                        if !seen.insert(f.clone()) {
                            return Err(format!("{name}: Rust field name collision: {k}"));
                        }
                        let path = format!("{name}/properties/{k}");
                        let ty = match semantic::refine(k, v, s, &path)? {
                            Some(ty) => ty,
                            None => self.ty(v, &format!("{name}{}", pascal(k)))?,
                        };
                        let required = s
                            .get("required")
                            .and_then(Value::as_array)
                            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(k)));
                        constructor_fields.push((f.clone(), ty.clone(), required));
                        code.push_str(&format!("\n#[serde(rename = {k:?})]\n"));
                        if required {
                            code.push_str(&format!(
                                "#[serde(deserialize_with = \"crate::required\")]\npub {f}: {ty},\n"
                            ));
                        } else {
                            code.push_str(&format!("#[serde(default, skip_serializing_if = \"crate::Field::is_missing\")]\npub {f}: crate::Field<{ty}>,\n"));
                        }
                    }
                }
                if !closed {
                    let f = "additional_fields";
                    if seen.contains(f) {
                        return Err(format!("{name}: reserved additional_fields collision"));
                    }
                    let extra = match s.get("additionalProperties") {
                        Some(v) if v.is_object() => self.ty(v, &format!("{name}Extra"))?,
                        _ => "serde_json::Value".into(),
                    };
                    code.push_str(&format!(
                        "\n#[serde(flatten)]\npub {f}: std::collections::BTreeMap<String,{extra}>,\n"
                    ));
                }
                code.push_str("}\n\n");
                code.push_str(&constructors(name, &constructor_fields, !closed));
                self.add(name, s, code)?;
                name.into()
            }
            _ => return Err("unreachable unsupported type".into()),
        };
        if nullable && ts.len() > 1 {
            Ok(format!("Option<{inner}>"))
        } else {
            Ok(inner)
        }
    }
}

pub struct Generated {
    pub source: String,
    pub manifest: Manifest,
}

pub fn generate(snapshot: &Snapshot) -> Result<Generated> {
    let revision = snapshot.revision()?;
    let contracts = snapshot.contracts()?;
    let mut opaque = vec![];
    for (path, s) in &contracts {
        checked(s, path, &mut opaque)?;
    }
    let mut compiler = Compiler::default();
    let mut methods = String::from("pub mod methods {\n");
    let mut client_methods = String::from("impl crate::Client {\n");
    let mut client_method_names = BTreeSet::new();
    let mut flavor_code = String::from("pub mod flavors {\n");
    let mut event_code = String::from("pub mod block_events {\n");
    let mut marker_names = BTreeSet::new();
    for (name, m) in snapshot.methods()? {
        let id = type_stem(&name);
        if !marker_names.insert(id.clone()) {
            return Err(format!("method marker collision {id}"));
        }
        let input = compiler.root(&m.input, &format!("{id}Request"))?;
        let output = compiler.root(&m.output, &format!("{id}Response"))?;
        let function = field(name.strip_prefix("com.superlogical.").unwrap_or(&name));
        if !client_method_names.insert(function.clone())
            || [
                "connect",
                "connect_for_capture",
                "connect_reconnecting",
                "establish",
                "welcome",
                "ended",
                "connection_state",
                "watch_connection",
                "revision",
                "client_id",
                "reconnect_token",
                "resumed",
                "endpoint",
                "subscribe",
                "with_timeout",
                "call",
                "call_with_seq",
                "call_unchecked_raw",
                "verify_contract",
                "validate_flavor",
                "decode_block_event",
                "close",
            ]
            .contains(&function.as_str())
        {
            return Err(format!(
                "{name}: generated Client method collision: {function}"
            ));
        }
        let empty = m.input.get("type").and_then(Value::as_str) == Some("object")
            && m.input.get("additionalProperties") == Some(&Value::Bool(false))
            && m.input
                .get("properties")
                .and_then(Value::as_object)
                .is_none_or(|p| p.is_empty());
        if empty {
            client_methods.push_str(&format!("pub async fn {function}(&self) -> crate::Result<{output}> {{\nself.call::<methods::{id}>(&{input}::new()).await\n}}\n\n"));
        } else {
            client_methods.push_str(&format!("pub async fn {function}(&self, request: &{input}) -> crate::Result<{output}> {{\nself.call::<methods::{id}>(request).await\n}}\n\n"));
        }
        methods.push_str(&format!("#[derive(Debug)]\npub struct {id};\n\nimpl crate::Method for {id} {{type Request=super::{input};type Response=super::{output};const NAME:&'static str={name:?};}}\n\n"));
    }
    let mut flavors = 0;
    let mut events = 0;
    let mut names = BTreeSet::new();
    for c in array(&snapshot.creators, "creators")? {
        let creator = text(c, "name")?;
        for f in array(c, "flavors")? {
            let name = text(f, "flavor")?;
            let id = type_stem(name);
            if !names.insert(format!("flavor/{id}")) {
                return Err(format!("flavor collision {id}"));
            }
            let options = compiler.root(&f["options_schema"], &format!("{id}Options"))?;
            flavor_code.push_str(&format!("pub struct {id};\n\nimpl crate::Flavor for {id} {{type Options=super::{options};const NAME:&'static str={name:?};}}\n\n"));
            flavors += 1;
        }
        if let Some(es) = c.pointer("/api/events").and_then(Value::as_object) {
            for (name, s) in es {
                let id = type_stem(&format!("{creator}.{name}"));
                if !names.insert(format!("event/{id}")) {
                    return Err(format!("event collision {id}"));
                }
                let ty = compiler.root(s, &format!("{id}Payload"))?;
                event_code.push_str(&format!("pub struct {id};\n\nimpl crate::BlockEvent for {id} {{type Payload=super::{ty};const CREATOR:&'static str={creator:?};const NAME:&'static str={name:?};}}\n\n"));
                events += 1;
            }
        }
    }
    methods.push_str("}\n");
    client_methods.push_str("}\n");
    flavor_code.push_str("}\n");
    event_code.push_str("}\n");
    let fingerprint = snapshot.fingerprint()?;
    let mut source = format!(
        "// Generated by rex-schema. Do not edit.\npub const API_REVISION:u32={revision};\n\npub const SCHEMA_FINGERPRINT:&str={fingerprint:?};\n\n"
    );
    for def in compiler.defs.values() {
        source.push_str(def);
        source.push('\n');
    }
    source.push_str(&methods);
    source.push('\n');
    source.push_str(&flavor_code);
    source.push('\n');
    source.push_str(&event_code);
    source.push('\n');
    source.push_str(&client_methods);
    opaque.sort();
    opaque.dedup();
    Ok(Generated {
        source,
        manifest: Manifest {
            api_revision: revision,
            fingerprint,
            methods: snapshot.methods()?.len(),
            flavors,
            block_events: events,
            opaque_paths: opaque,
        },
    })
}

/// Validate actual wire JSON against the same contract used to generate Rust types.
/// This enforces bounds, required-vs-null, enums, maps, and disjoint anyOf.
pub fn validate(schema: &Value, value: &Value) -> Result<()> {
    let anchors = checked(schema, "$", &mut vec![])?;
    validate_inner(schema, value, "$", &anchors, 0)
}

fn validate_inner(
    s: &Value,
    v: &Value,
    path: &str,
    anchors: &BTreeMap<String, Value>,
    depth: usize,
) -> Result<()> {
    if depth > 128 {
        return Err(format!("{path}: validation recursion limit"));
    }
    if let Some(r) = s.get("$ref").and_then(Value::as_str) {
        return validate_inner(&anchors[r], v, path, anchors, depth + 1);
    }
    if let Some(arms) = s.get("anyOf").and_then(Value::as_array) {
        if arms
            .iter()
            .any(|a| validate_inner(a, v, path, anchors, depth + 1).is_ok())
        {
            return Ok(());
        }
        return Err(format!("{path}: no anyOf branch matched"));
    }
    if let Some(expected) = s.get("const") {
        return if v == expected {
            Ok(())
        } else {
            Err(format!("{path}: expected {expected}"))
        };
    }
    let ts = types(s)?;
    if !ts.is_empty()
        && !ts.iter().any(|t| match t.as_str() {
            "null" => v.is_null(),
            "string" => v.is_string(),
            "object" => v.is_object(),
            "array" => v.is_array(),
            "integer" => v.is_i64() || v.is_u64(),
            "number" => v.is_number(),
            "boolean" => v.is_boolean(),
            _ => false,
        })
    {
        return Err(format!("{path}: expected {ts:?}"));
    }
    if let Some(e) = s.get("enum").and_then(Value::as_array)
        && !e.contains(v)
    {
        return Err(format!("{path}: unknown enum value"));
    }
    if v.is_null() {
        return Ok(());
    }
    if let Some(number) = v.as_f64() {
        for (k, low) in [("minimum", true), ("maximum", false)] {
            if let Some(bound) = s.get(k).and_then(Value::as_f64) {
                // Exact signed/unsigned integer comparison avoids f64 loss near u64::MAX.
                let bad = if let (Some(a), Some(b)) = (v.as_u64(), s[k].as_u64()) {
                    if low { a < b } else { a > b }
                } else if let (Some(a), Some(b)) = (v.as_i64(), s[k].as_i64()) {
                    if low { a < b } else { a > b }
                } else if low {
                    number < bound
                } else {
                    number > bound
                };
                if bad {
                    return Err(format!("{path}: violates {k} {bound}"));
                }
            }
        }
    }
    if let Some(items) = v.as_array() {
        if s.get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|n| items.len() < (n as usize))
            || s.get("maxItems")
                .and_then(Value::as_u64)
                .is_some_and(|n| items.len() > (n as usize))
        {
            return Err(format!("{path}: array length outside bounds"));
        }
        if let Some(schema) = s.get("items") {
            for (i, v) in items.iter().enumerate() {
                validate_inner(schema, v, &format!("{path}/{i}"), anchors, depth + 1)?;
            }
        }
    }
    if let Some(obj) = v.as_object() {
        if let Some(required) = s.get("required").and_then(Value::as_array) {
            for key in required {
                let key = key.as_str().unwrap();
                if !obj.contains_key(key) {
                    return Err(format!("{path}: missing required {key}"));
                }
            }
        }
        for (k, v) in obj {
            if let Some(schema) = s.get("properties").and_then(|p| p.get(k)) {
                validate_inner(schema, v, &format!("{path}/{k}"), anchors, depth + 1)?;
            } else {
                match s.get("additionalProperties") {
                    Some(Value::Bool(false)) => {
                        return Err(format!("{path}: unknown property {k}"));
                    }
                    Some(a) if a.is_object() => {
                        validate_inner(a, v, &format!("{path}/{k}"), anchors, depth + 1)?
                    }
                    _ => {}
                }
            }
        }
    }
    if s.get("format").and_then(Value::as_str) == Some("date-time")
        && let Some(t) = v.as_str()
    {
        chrono::DateTime::parse_from_rfc3339(t)
            .map_err(|_| format!("{path}: invalid RFC3339 date-time"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_keywords_fail() {
        let e = checked(
            &json!({"type":"string","pattern":"x"}),
            "test/path",
            &mut vec![],
        )
        .unwrap_err();
        assert!(e.contains("pattern") && e.contains("test/path"));
    }

    #[test]
    fn bounds_and_null() {
        let s = json!({"type":"object","properties":{"n":{"type":["integer","null"],"minimum":0,"maximum":65535}},"required":["n"],"additionalProperties":false});
        assert!(validate(&s, &json!({"n":null})).is_ok());
        for v in [
            json!({}),
            json!({"n":65536}),
            json!({"n":-1}),
            json!({"n":0,"extra":1}),
        ] {
            assert!(validate(&s, &v).is_err());
        }
    }

    #[test]
    fn recursive_anchor() {
        let s = json!({"type":"object","$anchor":"node","properties":{"next":{"$ref":"#node"}},"additionalProperties":false});
        assert!(validate(&s, &json!({"next":{"next":{}}})).is_ok());
        assert!(validate(&s, &json!({"next":{"bad":1}})).is_err());
    }

    #[test]
    fn unresolved_reference() {
        assert!(
            checked(&json!({"$ref":"#absent"}), "root", &mut vec![])
                .unwrap_err()
                .contains("unresolved")
        );
    }

    #[test]
    fn overlapping_union_rejected() {
        assert!(
            checked(
                &json!({"anyOf":[{"type":"string"},{"type":"string"}]}),
                "root",
                &mut vec![]
            )
            .is_err()
        );
    }

    #[test]
    fn disjoint_type_set_and_false_literal() {
        let schema = json!({"anyOf":[{"type":["string","number","null"]},{"const":false}]});
        for value in [json!("x"), json!(1), json!(0.5), Value::Null, json!(false)] {
            assert!(validate(&schema, &value).is_ok(), "{value}");
        }
        for value in [json!(true), json!([]), json!({})] {
            assert!(validate(&schema, &value).is_err(), "{value}");
        }
        for schema in [
            json!({"anyOf":[{"type":["string","number","null"]},{"type":"integer"}]}),
            json!({"anyOf":[{"const":false},{"type":"boolean"}]}),
            json!({"anyOf":[{"type":["string","number"],"minimum":0},{"const":false}]}),
            json!({"const":true}),
        ] {
            assert!(checked(&schema, "root", &mut vec![]).is_err(), "{schema}");
        }
    }

    #[test]
    fn docs_dont_remove_properties() {
        let s = json!({"type":"object","description":"doc","properties":{"description":{"type":"string","description":"doc"}}});
        assert_eq!(
            strip_docs(&s)["properties"]["description"],
            json!({"type":"string"})
        );
    }

    #[test]
    fn exact_unsigned_bounds() {
        let s = json!({"type":"integer","minimum":0,"maximum":18446744073709551614u64});
        assert!(validate(&s, &json!(18446744073709551615u64)).is_err());
    }

    #[test]
    fn datetime() {
        assert!(
            validate(
                &json!({"type":"string","format":"date-time"}),
                &json!("not a time")
            )
            .is_err()
        );
    }
}
