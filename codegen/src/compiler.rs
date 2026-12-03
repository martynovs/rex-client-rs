use super::schema::{any_of_branches, checked, types};
use super::{
    Manifest, Snapshot, semantic,
    snapshot::{Result, array, text},
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Rust type stem for a method, flavor, or block event.
///
/// `com.superlogical.<creator>.<item>` becomes `Rex<Item>`: the vendor and creator segments are
/// dropped except for FS operation names, which retain `Fs` to distinguish them from terminal
/// operations. Other vendors keep the full path, so third-party creators stay distinguishable.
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
    anchors: BTreeMap<String, Anchor>,
}

struct Anchor {
    object: String,
    nullable: bool,
}

impl Anchor {
    fn reference_type(&self) -> String {
        let ty = format!("Box<{}>", self.object);
        if self.nullable {
            format!("Option<{ty}>")
        } else {
            ty
        }
    }
}

const DERIVE: &str = "#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]\n";

impl Compiler {
    fn root(&mut self, s: &Value, name: &str) -> Result<String> {
        self.anchors.clear();
        // A nullable root may need both a named inner type and a public alias.
        let inner = if nullable_union(&types(s)?) {
            format!("{name}Value")
        } else {
            name.to_owned()
        };
        self.collect_anchors(s, &inner)?;
        let ty = self.ty(s, &inner)?;
        if ty != name {
            self.add(name, s, format!("pub type {name} = {ty};\n"))?;
        }
        Ok(name.into())
    }

    fn record_anchor(&mut self, s: &Value, anchor: &str, name: &str) -> Result<()> {
        let ts = types(s)?;
        if !ts.iter().any(|kind| kind == "object") {
            return Err(format!("{name}: expected an object anchor for #{anchor}"));
        }
        self.anchors
            .entry(format!("#{anchor}"))
            .or_insert_with(|| Anchor {
                object: name.into(),
                nullable: nullable_union(&ts),
            });
        Ok(())
    }

    fn collect_anchors(&mut self, s: &Value, name: &str) -> Result<()> {
        if let Some(a) = s.get("$anchor").and_then(Value::as_str) {
            self.record_anchor(s, a, name)?;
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
            return self
                .anchors
                .get(r)
                .map(Anchor::reference_type)
                .ok_or_else(|| format!("unresolved anchor {r}"));
        }
        if s.get("const") == Some(&Value::Bool(false)) {
            return Ok("crate::False".into());
        }
        if let Some(arms) = s.get("anyOf") {
            return self.union_type(s, arms, name);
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
            Some("string") => self.string_type(s, name)?,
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
            Some("object") => self.object_type(s, name)?,
            _ => return Err("unreachable unsupported type".into()),
        };
        if nullable_union(&ts) {
            Ok(format!("Option<{inner}>"))
        } else {
            Ok(inner)
        }
    }

    fn union_type(&mut self, s: &Value, arms: &Value, name: &str) -> Result<String> {
        let mut code = format!("{DERIVE}#[serde(untagged)]\npub enum {name} {{\n");
        for (i, arm) in any_of_branches(arms)?.iter().enumerate() {
            let ty = self.ty(arm, &format!("{name}Variant{i}"))?;
            code.push_str(&format!("Variant{i}({ty}),\n"));
        }
        code.push_str("}\n");
        self.add(name, s, code)?;
        Ok(name.into())
    }

    fn string_type(&mut self, s: &Value, name: &str) -> Result<String> {
        if let Some(values) = s.get("enum").and_then(Value::as_array) {
            let mut seen = BTreeSet::new();
            let mut code = format!("{DERIVE}pub enum {name} {{\n");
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
            Ok(name.into())
        } else {
            Ok("String".into())
        }
    }

    fn object_type(&mut self, s: &Value, name: &str) -> Result<String> {
        let props = s.get("properties").and_then(Value::as_object);
        let closed = s.get("additionalProperties") == Some(&Value::Bool(false));
        let mut code = DERIVE.to_string();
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
        Ok(name.into())
    }
}

fn nullable_union(types: &[String]) -> bool {
    types.len() > 1 && types.iter().any(|kind| kind == "null")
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
    let (methods, client_methods, method_count) = compile_methods(snapshot, &mut compiler)?;
    let (flavor_code, event_code, flavors, events) = compile_creators(snapshot, &mut compiler)?;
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
            methods: method_count,
            flavors,
            block_events: events,
            opaque_paths: opaque,
        },
    })
}

fn compile_methods(
    snapshot: &Snapshot,
    compiler: &mut Compiler,
) -> Result<(String, String, usize)> {
    let mut methods = String::from("pub mod methods {\n");
    let mut client_methods = String::from("impl crate::Client {\n");
    let mut client_method_names = BTreeSet::new();
    let mut marker_names = BTreeSet::new();
    let contracts = snapshot.methods()?;
    let count = contracts.len();
    for (name, m) in contracts {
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
    methods.push_str("}\n");
    client_methods.push_str("}\n");
    Ok((methods, client_methods, count))
}

fn compile_creators(
    snapshot: &Snapshot,
    compiler: &mut Compiler,
) -> Result<(String, String, usize, usize)> {
    let mut flavor_code = String::from("pub mod flavors {\n");
    let mut event_code = String::from("pub mod block_events {\n");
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
    flavor_code.push_str("}\n");
    event_code.push_str("}\n");
    Ok((flavor_code, event_code, flavors, events))
}
